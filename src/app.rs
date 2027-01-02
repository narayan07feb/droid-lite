//! The IDE window: project tree, editor tabs, search popups, completion, Compose panel, Gradle console.

mod android;
mod assist;
mod backup;
mod capture_ui;
mod comfort;
mod diff_view;
mod disk;
#[cfg(test)]
mod e2e;
mod find;
mod format_save;
mod git_ui;
mod gutter;
mod libs_ui;
mod libsrc_ui;
mod logcat_ui;
mod manifest_ui;
mod perf;
mod prs_ui;
mod rail;
mod refactor_ui;
mod run_ui;
mod saver;
mod tests_ui;
mod toasts;
mod translations;
mod tree;
mod typing;
mod usage_filter;
mod xref;

use crate::compose::{self, Lint, Severity, Stability};
use crate::edit;
use crate::gradle;
use crate::highlight::{self, error, info, warn};
use crate::icons as ic;
use crate::index::{self, Hit, Index};
use crate::keymap::{self, Action, Keymap};
use crate::kotlin::{Decl, FileSyms, scan};
use crate::lsp::{self, Lsp};
use crate::project::{Project, is_code, is_prose};
use crate::theme;
use egui::text::{CCursor, CCursorRange};
use egui::{Align, Align2, Color32, FontId, Key, Modifiers, RichText, TextEdit, Ui};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

/// Back/forward and recent-file lists are capped so a long session does not grow them forever.
const MAX_HISTORY: usize = 200;
const MAX_RECENT: usize = 50;

fn push_capped<T>(v: &mut Vec<T>, item: T) {
    v.push(item);
    if v.len() > MAX_HISTORY {
        v.remove(0);
    }
}

struct Tab {
    path: PathBuf,
    text: String,
    saved: String,
    /// Shared with the index (no copy per typing pause).
    syms: Arc<FileSyms>,
    lints: Vec<Lint>,
    /// Each underline stored once when the diagnostics arrive, then moved with each edit.
    diagnostics: Vec<(std::ops::Range<usize>, u8, String)>,
    /// The text the diagnostic ranges are for, and a new number for each new set.
    diag_text: String,
    diag_gen: u64,
    /// The text the set came for and its ranges: an undo back to that text gets them back.
    diag_set: (String, Vec<std::ops::Range<usize>>),
    /// One message per problem line, painted at its end, and the key of the problems it was made
    /// for: made again only when they change (an analysis), never per frame or per keystroke.
    line_problems: (u64, Vec<(usize, u8, String)>),
    /// Laid-out text, reused until the text, the problem marks or the zoom change.
    cache: Option<EditorCache>,
    /// The next layout must re-colour the whole file (set when analysis settles).
    recolor: bool,
    /// Text changed at this time and is not analysed yet; analysis waits for a typing pause.
    dirty_since: Option<Instant>,
    /// Byte offset to put the cursor at (and scroll to) on the next frame.
    goto: Option<usize>,
    cursor: usize,
    /// Selected byte range (empty when nothing is selected).
    selection: std::ops::Range<usize>,
    /// Changed on disk while this tab had unsaved edits.
    disk_changed: bool,
    deleted: bool,
    /// The file on disk cannot be read as text now (why): the editor keeps this tab's text.
    unreadable: Option<String>,
    /// A library source opened from a jar: navigate and copy, never edit or save.
    readonly: bool,
    git: git_ui::TabBlame,
    /// The Diff checkbox: the older version beside the editor.
    diff: diff_view::TabDiff,
    annotations: Option<gutter::Annotations>,
    /// Selection to set with the next `goto` (a find match).
    select: Option<std::ops::Range<usize>>,
    /// Cursor to set without scrolling the view (after an edit command).
    caret: Option<usize>,
    /// Matching-bracket pair for (rev, cursor).
    bracket: (u64, usize, Option<(usize, usize)>),
    /// Bumped on every text change; caches key on it.
    rev: u64,
    /// `rev` at the last analysis: the line-end problems key on it, so a keystroke lists none again.
    analysed: u64,
}

/// Lists each line's problem message when the problems or the analysis change.
// own fn, not inlined: inlined into `fn editor` it made the whole-file layout ~12 ms slower (s346)
#[inline(never)]
fn list_line_problems(tab: &mut Tab, build: &[(usize, u8, String)]) {
    // the same problems as the Problems list and the count, one message per line; LSP severity
    // 1 error, 2 warning, 3 information, 4 hint
    let sev = |s: u8| match s { 1 => 0_u8, 2 => 1, _ => 2 };
    let fixed = || {
        tab.lints
            .iter()
            .map(|l| (l.offset, if l.severity == Severity::Warning { 1_u8 } else { 2 }, &*l.message))
            .chain(build.iter().map(|(o, s, m)| (*o, sev(*s), &**m)))
    };
    let probs = || fixed().chain(tab.diagnostics.iter().map(|(r, s, m)| (r.start, sev(*s), &**m)));
    // keyed on the problems and the last analysis, not on each keystroke: while typing the lint
    // offsets wait for the next analysis and the diagnostics count by their set; a new analysis
    // lists them again, so a new line above a problem moves its message too
    let pkey = {
        use std::hash::{Hash, Hasher};
        let mut h = std::hash::DefaultHasher::new();
        // the diagnostics by their set: their move with each edit lists nothing again
        fixed().for_each(|p| p.hash(&mut h));
        tab.diag_gen.hash(&mut h);
        tab.analysed.hash(&mut h);
        h.finish()
    };
    if tab.line_problems.0 != pkey {
        let list: Vec<(usize, u8, &str)> = probs().collect();
        tab.line_problems = (pkey, gutter::line_problems(&tab.text, &list));
    }
}

/// A file's name for the status bar.
fn short_name(p: &Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// The windows over the editor: the search or picker kind, then Settings, the shortcuts, a
/// refactoring, local history, the usages dropdown.
type Dialogs = (Option<SearchKind>, [bool; 5]);

/// Test gates: a worker waits while its gate is set, so a test can act before the answer comes.
#[cfg(test)]
pub(crate) mod hold {
    use std::sync::atomic::{AtomicBool, Ordering};
    pub static RESOLVE: AtomicBool = AtomicBool::new(false);
    pub static LOOKUP: AtomicBool = AtomicBool::new(false);
    pub static FETCH: AtomicBool = AtomicBool::new(false);
    pub static OTHER: AtomicBool = AtomicBool::new(false);
    /// Blocks while `gate` is set (30 s at most, so a failed test cannot hang the next one).
    pub fn wait(gate: &AtomicBool) {
        let start = std::time::Instant::now();
        while gate.load(Ordering::SeqCst) && start.elapsed().as_secs() < 30 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

/// A Go to File hit for `p` (no score).
fn file_hit(root: &Path, p: &Path) -> Hit {
    Hit {
        name: p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        detail: p
            .strip_prefix(root)
            .unwrap_or(p)
            .parent()
            .map(|d| d.display().to_string())
            .unwrap_or_default(),
        path: p.to_path_buf(),
        offset: 0,
        score: 0,
    }
}

fn file_name<'x>(p: &'x &PathBuf) -> &'x str {
    p.file_name().and_then(|n| n.to_str()).unwrap_or("")
}

/// Go to File's ranking of `paths` under `root` (`recent`: Recent files' order of equal names),
/// on the window thread or on a worker.
fn rank_files<'p>(
    q: &str,
    paths: &mut dyn Iterator<Item = &'p PathBuf>,
    limit: usize,
    recent: bool,
    root: &Path,
    near: &dyn Fn(&Path) -> index::Near,
) -> Vec<Hit> {
    let ranked = match q.contains('/') {
        // a folder in the query: matched on the path from the project root
        true => {
            // from the root folder's name: `proj/app/x` and `app/x` both match
            let base = root.parent().unwrap_or(root);
            let rel: Vec<_> = paths
                .map(|p| {
                    let s = p.strip_prefix(base).unwrap_or(p).to_string_lossy();
                    (s.replace(std::path::MAIN_SEPARATOR, "/"), p)
                })
                .collect();
            index::rank_paths(q, rel.iter().map(|(s, p)| (s.as_str(), *p)), limit)
                .unwrap_or_else(|| {
                    index::rank_by(q, rel.iter().map(|x| x.1), file_name, limit)
                })
        }
        // Android Studio's order of equal names: by name without the extension, nearer,
        // fewer folders, the path from the root (`GotoFileItemProvider`; its root is the
        // outermost content root, `GotoFileModel.getTopLevelRoot`: the root module's)
        false => {
            // Java's string order: by UTF-16 units (in ASCII the bytes' order)
            let utf16 = |a: &str, b: &str| match a.is_ascii() && b.is_ascii() {
                true => a.cmp(b),
                false => a.encode_utf16().cmp(b.encode_utf16()),
            };
            let stem = |a: &Path, b: &Path| {
                let a = a.file_stem().unwrap_or_default().to_string_lossy();
                let b = b.file_stem().unwrap_or_default().to_string_lossy();
                match a.is_ascii() && b.is_ascii() {
                    true => index::ascii_lower(&a).cmp(index::ascii_lower(&b)),
                    false => utf16(&a.to_lowercase(), &b.to_lowercase()),
                }
            };
            let depth = |p: &Path| p.components().count().max(2);
            let tie = |a: &&PathBuf, b: &&PathBuf| {
                stem(a, b)
                    .then_with(|| near(b).cmp(&near(a)))
                    .then_with(|| {
                        let ra = a.strip_prefix(root).unwrap_or(a);
                        let rb = b.strip_prefix(root).unwrap_or(b);
                        // the slashes of the parent with a `/` after it: a file at the
                        // root has one, as one a folder down
                        (depth(ra).cmp(&depth(rb)))
                            // the full name as a string (`a-b/x` before `a/x`)
                            .then_with(|| {
                                let (a, b) = (ra.to_string_lossy(), rb.to_string_lossy());
                                utf16(&a, &b)
                            })
                    })
            };
            match recent {
                true => index::rank_by(q, paths, file_name, limit),
                false => index::rank_by_tie(q, paths, file_name, limit, tie),
            }
        }
    };
    ranked
        .into_iter()
        .map(|(score, p)| Hit {
            score,
            ..file_hit(root, p)
        })
        .collect()
}

/// Files of other kinds ([`Project::other`]) that may match `q`: one without a letter of the query
/// cannot. No filter for a `!` (it asks for a letter missing) or a `..` (it drops the folder
/// before it).
fn survivors<'a>(other: &'a [PathBuf], letters: &'a [(u64, u64)], q: &str) -> impl Iterator<Item = &'a PathBuf> {
    // the ranker reads only the first 1000 characters (`index::rank`)
    let q = q.char_indices().nth(1000).map_or(q, |(i, _)| &q[..i]);
    let want = match q.contains('!') || q.contains("..") {
        true => 0,
        false => crate::project::letters(q),
    };
    let want = if want == u64::MAX { 0 } else { want };
    let path = q.contains('/');
    other.iter().zip(letters).filter_map(move |(f, &(name, full))| {
        ((if path { full } else { name }) & want == want).then_some(f)
    })
}

/// More files of other kinds than this that may match a query are ranked on a worker.
const OTHER_SYNC: usize = 1000;

/// The worker's count of ranked files of other kinds: Go to File's 60, and Search Everywhere's 15
/// plus the recent files it may remove from them.
const OTHER_LIMIT: usize = if 15 + MAX_RECENT > 60 { 15 + MAX_RECENT } else { 60 };

/// What a ranking of Go to File's files of other kinds depends on: the name query, the list
/// ([`Project::other_gen`]), the tabs (nearness) and `nav`. The worker's answer and its kept copy
/// each belong to one key; another key makes them stale.
#[derive(Clone, PartialEq, Debug)]
struct OtherKey {
    name: String,
    list: u64,
    tabs: Vec<PathBuf>,
    active: Option<PathBuf>,
    nav: u64,
}

/// Go to File's files of other kinds: ranked here (`Now`), on a worker still (`Wait`: none yet),
/// or the worker's ranking for this query.
enum OtherPart<'a> {
    Now,
    Wait,
    Ready(&'a str, &'a [Hit]),
    /// The files that passed the letter filter for this query, scanned once ([`App::refresh`]).
    Rows(&'a str, Vec<&'a PathBuf>),
}

/// [`index::near`] with `here` as Android Studio's context (the file in the editor) and `open`
/// the tabs' files.
fn near_from<'a>(here: Option<&'a Path>, open: Vec<PathBuf>, project: Option<&'a Project>) -> impl Fn(&Path) -> index::Near + 'a {
    // a project file outside the included modules is the root module's, as in Android Studio
    let module = move |p: &Path| {
        // a file in a library archive is no module's, even in the project
        if libs_ui::is_lib_path(p) {
            return None;
        }
        let x = project?;
        let root = p.starts_with(&x.root).then_some(&*x.root);
        x.module_of(p).map(|m| &*m.dir).or(root)
    };
    let open = move |p: &Path| open.iter().any(|t| t == p);
    // each module's build file, read once for this search, in lower case
    let builds = std::cell::RefCell::new(HashMap::<PathBuf, String>::new());
    let known = move |m: &Path, set: &str| {
        if index::known_set(set, "") {
            return true;
        }
        let mut b = builds.borrow_mut();
        if !b.contains_key(m) {
            // a regular file only: a pipe or a device could block the search
            let file = |f| {
                let p = m.join(f);
                p.is_file().then(|| std::fs::read_to_string(p).ok()).flatten()
            };
            let text = file("build.gradle.kts").or_else(|| file("build.gradle"));
            b.insert(m.to_path_buf(), index::lower(&text.unwrap_or_default()));
        }
        index::known_set(set, &b[m])
    };
    // each path once a search: the sorts ask again for each compare
    let seen = std::cell::RefCell::new(HashMap::<PathBuf, index::Near>::new());
    move |p: &Path| {
        if let Some(n) = seen.borrow().get(p) {
            return *n;
        }
        let n = index::near(p, here, &open, module, &known);
        seen.borrow_mut().insert(p.to_path_buf(), n);
        n
    }
}

/// A text version no tab had before: a tab opened again never repeats one, so a result worked
/// out for an older text of its file is never taken for this one.
fn new_rev() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl Tab {
    fn open(path: &Path, text: String) -> Tab {
        Tab {
            path: path.to_path_buf(),
            saved: text.clone(),
            text,
            syms: Arc::default(),
            lints: Vec::new(),
            diagnostics: Vec::new(),
            diag_text: String::new(),
            diag_gen: 0,
            diag_set: (String::new(), Vec::new()),
            line_problems: (0, Vec::new()),
            cache: None,
            recolor: false,
            dirty_since: None,
            goto: None,
            cursor: 0,
            selection: 0..0,
            disk_changed: false,
            deleted: false,
            unreadable: None,
            readonly: crate::libs::is_archive_path(path) || crate::libsrc::read_only_source(path),
            git: Default::default(),
            diff: Default::default(),
            rev: new_rev(),
            analysed: 0,
            annotations: None,
            select: None,
            caret: None,
            bracket: (u64::MAX, 0, None),
        }
    }

    fn dirty(&self) -> bool {
        self.text != self.saved
    }
    /// The text changed: caches key on `rev`; analysis follows after a typing pause.
    fn mark_edited(&mut self) {
        self.rev = new_rev();
        self.dirty_since = Some(Instant::now());
    }

    /// New diagnostics (start offsets in the current text) replace the old ones; each underline
    /// ends at the end of its word in this text.
    fn set_diagnostics(&mut self, diags: Vec<(usize, u8, String)>) {
        self.diagnostics = diags
            .into_iter()
            .map(|(o, s, m)| (o..word_bounds(&self.text, o).1.max(o + 1), s, m))
            .collect();
        self.diag_text = if self.diagnostics.is_empty() { String::new() } else { self.text.clone() };
        self.diag_set = (self.diag_text.clone(), self.diagnostics.iter().map(|d| d.0.clone()).collect());
        self.diag_gen = new_rev();
        self.recolor = true;
    }

    /// Moves the diagnostic ranges over the edits since they were stored, by the rules
    /// `highlight::patch` moves the colours by, so underline, hover and list stay on their word.
    /// Where `patch` cannot draw the same (an edit over a range's edge, or several edits at once)
    /// the next layout re-colours from the moved ranges.
    fn follow_edits(&mut self) {
        if self.diagnostics.is_empty() || self.diag_text == self.text {
            return;
        }
        if self.text == self.diag_set.0 {
            // back to the text they came for (an undo): their own ranges again
            for (d, r) in self.diagnostics.iter_mut().zip(&self.diag_set.1) {
                d.0 = r.clone();
            }
            self.recolor = true;
        } else {
            let span = highlight::edit_span(&self.diag_text, &self.text);
            let old_len = self.diag_text.len();
            for d in &mut self.diagnostics {
                let (r, exact) = highlight::shift(&d.0, span, old_len);
                d.0 = r;
                self.recolor |= !exact;
            }
        }
        self.diag_text.clone_from(&self.text);
    }

    fn reanalyse(&mut self) {
        self.rev = new_rev();
        self.analysed = self.rev;
        self.syms = Arc::new(crate::kotlin::scan_file(&self.path, &self.text));
        self.lints = if is_code(&self.path) {
            compose::lint(&self.text, &self.syms)
        } else {
            Vec::new()
        };
        self.recolor = true;
        self.dirty_since = None;
    }
}

/// Times the parts of a frame. A frame over `LIMIT` is reported with its slowest part, so a
/// freeze is never silent: it shows in the status bar and on stderr.
struct Watchdog {
    start: Instant,
    stages: Vec<(&'static str, f32)>,
}

impl Watchdog {
    fn start() -> Watchdog {
        Watchdog {
            start: Instant::now(),
            stages: Vec::new(),
        }
    }

    fn stage<R>(&mut self, name: &'static str, f: impl FnOnce() -> R) -> R {
        let t = Instant::now();
        let r = f();
        self.stages.push((name, t.elapsed().as_secs_f32() * 1000.0));
        r
    }

    /// The frame's total time and parts, and the report for a slow frame. The first frames
    /// (fonts, first layout) are never reported.
    fn finish(self, frame: u64) -> (f32, Vec<(&'static str, f32)>, Option<String>) {
        let total = self.start.elapsed().as_secs_f32() * 1000.0;
        let report = self.report(frame, total);
        (total, self.stages, report)
    }

    fn report(&self, frame: u64, total: f32) -> Option<String> {
        if frame <= 3 || total < perf::SLOW_MS {
            return None;
        }
        let (name, ms) = self
            .stages
            .iter()
            .cloned()
            .fold(("", 0.0), |a, b| if b.1 > a.1 { b } else { a });
        Some(format!(
            "slow frame {total:.0} ms, mostly {name} ({ms:.0} ms)"
        ))
    }
}

/// Coloured text and its layout, reused across frames and patched while typing.
struct EditorCache {
    key: u64,
    job: egui::text::LayoutJob,
    galley: std::sync::Arc<egui::Galley>,
    /// One galley per line of `job`, joined into `galley`: a key lays out only the lines it touched.
    lines: Vec<std::sync::Arc<egui::Galley>>,
    /// A tiny galley laid out each frame: a new one means epaint cleared its atlas and galley cache.
    probe: std::sync::Arc<egui::Galley>,
    /// `galley` with room for the link rows, and the key of the rows it was made for.
    shown: Option<(u64, std::sync::Arc<egui::Galley>)>,
}

/// Analysis waits this long after the last keystroke, so typing in big files stays smooth.
const SETTLE: std::time::Duration = std::time::Duration::from_millis(150);
/// How long quitting waits for saves on their way (unless asked twice): then what is still
/// unsaved is kept in local history. The window waits for them without blocking first
/// ([`App::guard_close`]), so this is for saves the quit itself started.
const SAVE_WAIT_ON_QUIT: std::time::Duration = std::time::Duration::from_secs(10);

/// How many notices of actions that did not run stay in the status bar ([`App::notice`]).
const NOTICES_KEPT: usize = 5;

/// An action that must come after the saves on their way (a revert, a refactor, a git command):
/// it runs once they landed, unless an open tab's text changed meanwhile, a file it writes was
/// opened and typed in meanwhile, or for a git action the branch or the git index moved. One
/// per `key`: asking again replaces it. Actions run in the order asked, also one asked for once
/// the saves landed while others still wait.
struct AfterSaves {
    /// What it says in the status bar ("Revert User.kt").
    what: String,
    /// What it is: its kind and the file's full path ("revert /p/a/User.kt").
    key: String,
    /// The open tabs' text versions when it was asked for ([`App::tab_revs`]), or as the action
    /// before it left them, and the files it writes that were not open then (`None`).
    revs: Vec<(PathBuf, Option<u64>)>,
    /// A git action: the repository, its state then and its state when it is to run.
    git: Option<GitCheck>,
    run: Box<dyn FnOnce(&mut App)>,
}

/// The first file open both when an action was asked for (`asked`) and now (`now`: path,
/// version, unsaved) whose text changed in between, or a file it writes opened since with
/// unsaved typing. Other tabs opened, closed or moved meanwhile change no text.
fn text_changed<'a>(
    asked: &[(PathBuf, Option<u64>)],
    now: &'a [(PathBuf, u64, bool)],
) -> Option<&'a Path> {
    now.iter()
        .find(|(p, rev, dirty)| {
            asked.iter().any(|(q, was)| {
                q == p
                    && match was {
                        Some(was) => was != rev,
                        None => *dirty,
                    }
            })
        })
        .map(|(p, ..)| p.as_path())
}

/// The states ([`crate::git::state_stamp`]) a git action waiting for the saves is checked by,
/// each worked out on a thread of its own, never the window's.
struct GitCheck {
    root: PathBuf,
    asked: Stamp,
    now: Option<Stamp>,
}

/// How a repository's state is worked out: [`crate::git::state_stamp`] (tests put in others).
type StampFn = fn(&Path) -> Option<String>;

enum Stamp {
    Waiting(Receiver<(Option<String>, bool)>),
    /// The state (`None`: git did not answer), and whether a git command of this app changed the
    /// repository while it was worked out ([`crate::git::writes`]): then it may be the state
    /// from before that command or after it.
    Got(Option<String>, bool),
}

impl Stamp {
    /// The state of the repository at `root`, worked out on a thread; a frame is asked for when
    /// it is in.
    fn start(root: &Path, ctx: Option<egui::Context>, stamp: StampFn) -> Stamp {
        let (tx, rx) = channel();
        let root = root.to_path_buf();
        let writes = crate::git::writes(&root);
        std::thread::spawn(move || {
            let s = stamp(&root);
            let _ = tx.send((s, crate::git::writes(&root) != writes));
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
        Stamp::Waiting(rx)
    }

    /// The state, once it is in.
    fn poll(&mut self) -> Option<&Option<String>> {
        if let Stamp::Waiting(rx) = self {
            match rx.try_recv() {
                Ok((s, moved)) => *self = Stamp::Got(s, moved),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => *self = Stamp::Got(None, false),
                Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            }
        }
        match self {
            Stamp::Got(s, _) => Some(s),
            Stamp::Waiting(_) => None,
        }
    }

    /// A git command of this app ran while the state was worked out.
    fn moved(&self) -> bool {
        matches!(self, Stamp::Got(_, true))
    }

    /// Waits until the state is in (tests).
    #[cfg(test)]
    fn wait(&mut self) {
        if let Stamp::Waiting(rx) = self {
            *self = match rx.recv() {
                Ok((s, moved)) => Stamp::Got(s, moved),
                Err(_) => Stamp::Got(None, false),
            };
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum SearchKind {
    Class,
    File,
    Symbol,
    Everywhere,
    Recent,
    Structure,
    FindInFiles,
    GotoLine,
    /// A fixed list from `Search::pinned`.
    Pick,
    /// Every command, by name (⇧⌘A).
    Actions,
}

impl SearchKind {
    fn action(self) -> Action {
        match self {
            SearchKind::Class => Action::GotoClass,
            SearchKind::File => Action::GotoFile,
            SearchKind::Symbol => Action::GotoSymbol,
            SearchKind::Everywhere => Action::Everywhere,
            SearchKind::Recent => Action::Recent,
            SearchKind::Structure => Action::Structure,
            SearchKind::FindInFiles => Action::FindInFiles,
            SearchKind::GotoLine => Action::GotoLine,
            SearchKind::Pick => Action::Implementations,
            SearchKind::Actions => Action::Palette,
        }
    }
    fn hint(self) -> &'static str {
        match self {
            SearchKind::FindInFiles => "Text to find in every file, then Enter",
            SearchKind::GotoLine => "line or line:column, then Enter",
            SearchKind::Actions => "Type a command: rename, logcat, run app, focus…",
            _ => "Type to search; camel humps work: HSVM → HomeScreenViewModel",
        }
    }
}

struct Search {
    kind: SearchKind,
    query: String,
    hits: Vec<Hit>,
    selected: usize,
    stale: bool,
    /// For a picker (implementations, several declarations): the fixed list to filter, and its title.
    pinned: Vec<Hit>,
    title: Option<String>,
    wide: Wide,
    /// Go to File's files of other kinds, when more may match than [`OTHER_SYNC`]: the worker's
    /// ranking for a key, and the key and answer of the one running.
    other: Option<(OtherKey, Vec<Hit>)>,
    other_rx: Option<(OtherKey, Receiver<Vec<Hit>>)>,
    /// A row the user moved to that a new ranking's interim list lacks: selected again when the
    /// answer has it ([`App::refresh_keep`]).
    keep: Option<(PathBuf, usize)>,
}

impl Search {
    fn new(kind: SearchKind) -> Search {
        Search {
            kind,
            query: String::new(),
            hits: Vec::new(),
            selected: 0,
            stale: true,
            pinned: Vec::new(),
            title: None,
            wide: Wide::default(),
            other: None,
            other_rx: None,
            keep: None,
        }
    }
}

/// Android Studio's "include non-project items" in Go to Class, Go to Symbol and Search
/// Everywhere: off when the window opens, so only project items are listed. A query that finds
/// nothing in the project turns it on by itself, until the query no longer holds that text; the
/// same shortcut again turns it on or off by hand, and then it stays as set.
#[derive(Default)]
struct Wide {
    on: bool,
    /// The query that found nothing in the project: why it is on.
    not_found: Option<String>,
    by_hand: bool,
    /// The state of each Go to kind of this window (Class, File, Symbol, Everywhere), as Android
    /// Studio's tabs keep theirs.
    tabs: [bool; 4],
    /// The shortcut was pressed again: turn it on or off at the next search, after the edits of
    /// that frame.
    toggle: bool,
    /// The query of the last search: the text rule runs only when it changed.
    last: String,
}

impl Wide {
    fn tab(kind: SearchKind) -> Option<usize> {
        [SearchKind::Class, SearchKind::File, SearchKind::Symbol, SearchKind::Everywhere]
            .iter()
            .position(|&k| k == kind)
    }

    /// Sets the state of `kind`'s tab; a change in Search Everywhere holds for every tab (its
    /// `setEverywhere`).
    fn set(&mut self, kind: SearchKind, on: bool) {
        if kind == SearchKind::Everywhere && on != self.on {
            self.tabs = [on; 4];
        }
        self.on = on;
        if let Some(i) = Wide::tab(kind) {
            self.tabs[i] = on;
        }
    }

    /// Before a search of a changed `q`: an automatic switch ends once the query no longer holds
    /// the text that found nothing (more than one UTF-16 unit, as Java counts).
    fn text(&mut self, kind: SearchKind, q: &str) {
        if q == self.last {
            return;
        }
        if !self.by_hand
            && let Some(nf) = &self.not_found
            && !(nf.encode_utf16().count() > 1 && q.contains(nf.as_str()))
        {
            self.set(kind, false);
            self.not_found = None;
        }
        self.last = q.to_string();
    }

    /// A second press of the shortcut, after the edits before it: on or off by hand.
    fn press(&mut self, kind: SearchKind) {
        if std::mem::take(&mut self.toggle) {
            self.set(kind, !self.on);
            self.not_found = None;
            self.by_hand = true;
        }
    }
}

/// The usages dropdown: the name, where it opens, the selected row and the declaration to leave out.
struct UsagesPopup {
    word: String,
    pos: egui::Pos2,
    selected: usize,
    decl: (PathBuf, usize),
    /// The frame it opened in: that ⌘-click is not a click outside it.
    frame: u64,
    /// The results were shown once: a filter change that leaves one usage does not jump.
    settled: bool,
}

struct Completion {
    /// The file it was opened in: another tab never shows it.
    path: PathBuf,
    start: usize,
    items: Vec<Item>,
    /// Our own entries as first listed: each answer of kotlin-lsp is merged with these, not with
    /// an earlier answer
    own: Vec<Item>,
    /// the word it was listed for: the list ends when another word stands there
    typed: String,
    selected: usize,
    /// kotlin-lsp was asked; not yet when it was starting or behind
    asked: bool,
}

#[derive(Clone)]
struct Item {
    label: String,
    detail: String,
    insert: String,
    import: Option<String>,
    /// A live template (`comp`, `vm`…) to expand instead of inserting `insert`.
    template: Option<&'static crate::android_kit::Template>,
}

/// A file's text read by a worker, with whether the editor must open it read-only.
struct Preread {
    text: String,
    readonly: bool,
}

/// A file of a kind the project does not index ([`Project::other`]) larger than this opens no tab.
const OTHER_MAX_BYTES: u64 = 8 << 20;

/// The text of a file of a kind the project does not index, or the one line that says why it does
/// not open: too large (checked before any read), or not text (not UTF-8, or a NUL in it).
fn read_other(path: &Path) -> Result<String, String> {
    let name = path.display();
    let len = std::fs::metadata(path).map_err(|e| format!("Cannot read {name}: {e}"))?.len();
    if len > OTHER_MAX_BYTES {
        return Err(format!(
            "{name} is too large to open ({} MiB; the limit is {} MiB)",
            len >> 20,
            OTHER_MAX_BYTES >> 20
        ));
    }
    let not_text = || format!("{name} is not text, so it does not open");
    match std::fs::read_to_string(path) {
        Ok(text) if text.contains('\0') => Err(not_text()),
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => Err(not_text()),
        Err(e) => Err(format!("Cannot read {name}: {e}")),
    }
}

fn found_line(path: &Path, text: &str, o: usize) -> FoundLine {
    let mut l = found_line_on(path, text, o, 0);
    l.line = text[..l.offset].matches('\n').count() + 1;
    l
}

/// The found line at `o`, with its line number given (many hits in one file count on from the last).
fn found_line_on(path: &Path, text: &str, o: usize, line: usize) -> FoundLine {
    // an offset from another version of the file is kept inside this one
    let mut o = o.min(text.len());
    while !text.is_char_boundary(o) {
        o -= 1;
    }
    let ls = text[..o].rfind('\n').map_or(0, |i| i + 1);
    let le = text[o..].find('\n').map_or(text.len(), |i| o + i);
    FoundLine {
        path: path.to_path_buf(),
        offset: o,
        line,
        text: text[ls..le].trim().chars().take(160).collect(),
        access: None,
    }
}

#[derive(Clone)]
struct FoundLine {
    path: PathBuf,
    offset: usize,
    line: usize,
    text: String,
    /// How a use of a property or accessor touches it (Find usages groups writes and reads).
    access: Option<crate::accessors::Access>,
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum Bottom {
    Problems,
    Build,
    Find,
    Logcat,
    Tests,
    Performance,
}

/// The right panel's tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Right {
    Compose,
    /// Current changes: the branch / PR's files and uncommitted work.
    Changes,
}

/// What the Compose panel shows for one composable; rebuilt only when its inputs change.
struct ComposeView {
    key: (PathBuf, u64, u64, u64, String),
    tree: Vec<compose::Node>,
}

/// The Compose panel's preview cards, drawn by the preview worker (`preview.rs`).
#[derive(Default)]
struct Previews {
    client: Option<crate::preview::Client>,
    /// The file the cards belong to; cards of another file are not shown.
    file: Option<PathBuf>,
    cards: Vec<(String, Result<egui::TextureHandle, String>)>,
    /// The latest status or skip reason, and whether a render is under way.
    note: String,
    busy: bool,
    /// (done, total) of the current step when the count is known: a filling bar, else a moving one.
    progress: Option<(u64, u64)>,
    /// The previews being drawn, so their loading cards show before the pictures come.
    pending: Vec<String>,
    /// The card open full size.
    zoom: Option<usize>,
    /// The file and the hash of its saved text last sent, so each open or save renders once.
    sent: Option<(PathBuf, u64)>,
    /// Files saved since the last request: the preview reads their packages and names again.
    saved: Vec<PathBuf>,
}

/// What the worker needs to draw a tab's previews: its top-level `@Preview` functions (their class is
/// the file's `…Kt` class); None when it has none.
fn preview_request(tab: &Tab, project: Option<&crate::project::Project>) -> Option<crate::preview::Request> {
    let previews: Vec<String> = tab
        .syms
        .decls
        .iter()
        .filter(|d| d.is_preview() && d.container.is_none())
        .map(|d| d.name.clone())
        .collect();
    (!previews.is_empty()).then(|| crate::preview::Request {
        file: tab.path.clone(),
        class: crate::device::preview_name(&tab.syms.package, &tab.path, None, "x")
            .trim_end_matches(".x")
            .to_string(),
        previews,
        seq: 0,
        project: project.map(|p| crate::preview::ProjectRef {
            root: p.root.clone(),
            scripts: p
                .files
                .iter()
                .filter(|f| f.extension().is_some_and(|e| e == "kts" || e == "gradle"))
                .cloned()
                .collect(),
            files: std::sync::Arc::new(p.files.clone()),
            changed: Vec::new(),
        }),
    })
}

/// The ⌘-hovered name, a resource reference it may be (kind, name), and its response.
type HoverWord = (String, usize, Option<(String, String)>, egui::Response);

/// A project opened on a worker thread: files, index, git branch and the tree.
type Opened = (
    Project,
    Index,
    Option<String>,
    Vec<tree::Node>,
    crate::resources::Resources,
);

/// Grey bars where lines of code or tree rows will be, with lengths and indents that vary a
/// little. Still: the loader needs no animation to read as loading.
fn skeleton_lines(painter: &egui::Painter, rect: egui::Rect, rows: usize) {
    let fill = Color32::from_white_alpha(14);
    for i in 0..rows {
        let y = rect.top() + i as f32 * 22.0;
        if y + 10.0 > rect.bottom() {
            break;
        }
        let indent = [0.0, 24.0, 24.0, 48.0][i % 4];
        let len = [0.55, 0.8, 0.35, 0.7, 0.9, 0.45][i % 6] * rect.width().min(560.0);
        let bar = egui::Rect::from_min_size(egui::pos2(rect.left() + indent, y), egui::vec2(len, 10.0));
        painter.rect_filled(bar, 3.0, fill);
    }
}

/// The steps of opening a project, in order. The loader lists them and marks the one under way.
const OPEN_STEPS: [&str; 5] = [
    "Listing files",
    "Building the symbol index",
    "Reading the git branch",
    "Building the file tree",
    "Scanning resources",
];

/// What the opening worker reports to the loader: the project's name, the step under way (an index
/// into [`OPEN_STEPS`], `OPEN_STEPS.len()` when all are done), the files found, and when it began.
#[derive(Default)]
struct OpenProgress {
    name: String,
    step: usize,
    files: usize,
    started: Option<Instant>,
}

/// A ⌘-hover usage count: key, index generation asked at, the usages.
type UsageCount = (String, u64, Vec<FoundLine>);

pub struct App {
    project: Option<Project>,
    tree: Vec<tree::Node>,
    tree_view: tree::View,
    /// The Project panel's file filter.
    tree_filter: String,
    /// File to show in the Project tree, and the frames left to keep it scrolled into view.
    locate: Option<(PathBuf, u8)>,
    index: crate::index::Shared,
    /// The one background worker for what names mean, usages and Hilt links.
    xref: xref::Xref,
    indexing: Option<Receiver<Opened>>,
    /// The opening worker's step and counts, read by the loader each frame.
    open_progress: Arc<Mutex<OpenProgress>>,
    /// kotlin-lsp was started (or found missing) for this project.
    lsp_tried: bool,
    /// The one-variant sync of this project failed: sync every variant until it is opened
    /// again or kotlin-lsp is turned off and on.
    lsp_every_variant: bool,
    stability: HashMap<String, Stability>,
    stability_rx: Option<Receiver<HashMap<String, Stability>>>,
    lsp: Option<Lsp>,
    tabs: Vec<Tab>,
    manifest_view: manifest_ui::View,
    /// Canonical paths of manifests opened as read-only contributors (libraries, outside files):
    /// they stay protected when opened or written again.
    readonly_paths: std::collections::HashSet<PathBuf>,
    /// Bumped when a Gradle run finishes: the generation of the merged manifest artifacts.
    manifest_gen: u64,
    /// Whether a module's build script is a merged-view entry point (no source manifest), found
    /// on a worker and kept for a few seconds, so tab drawing never stats a file.
    nosrc_cache: std::cell::RefCell<manifest_ui::Facts<bool>>,
    /// A module's build variants, read from its build script on a worker and kept a few seconds.
    variants_cache: std::cell::RefCell<manifest_ui::Facts<Vec<String>>>,
    active: usize,
    history: Vec<(PathBuf, usize)>,
    forward: Vec<(PathBuf, usize)>,
    recent: Vec<PathBuf>,
    search: Option<Search>,
    completion: Option<Completion>,
    gradle: Option<gradle::Run>,
    gradle_task: String,
    console: Vec<String>,
    /// The last Gradle run's end (its exit code, None when stopped); None before any (the Build room).
    build_done: Option<Option<i32>>,
    found: Vec<FoundLine>,
    /// Goes up each time `found` is replaced or added to (the Find panel's rows follow it).
    found_gen: u64,
    /// The Find panel's filtered rows, kept between redraws.
    find_shown: usage_filter::Shown,
    find_rx: Option<Receiver<Vec<FoundLine>>>,
    /// kotlin-lsp references that came back before the project search ended.
    lsp_found: Option<Vec<FoundLine>>,
    /// kotlin-lsp's references are not merged into the current usages list.
    lsp_refs_off: bool,
    /// Android Studio style usages dropdown at the caret (⌘-click on a declaration).
    usages_popup: Option<UsagesPopup>,
    logcat: logcat_ui::LogcatView,
    run: run_ui::RunState,
    capture: capture_ui::CaptureState,
    /// The caret's screen position last frame, where popups open.
    caret_pos: Option<egui::Pos2>,
    bottom: Bottom,
    right: Right,
    selected_composable: Option<String>,
    textures: HashMap<PathBuf, (SystemTime, egui::TextureHandle)>,
    shift_down: bool,
    /// A diff jump to another file, waiting for that file's compare.
    land_jump: Option<diff_view::Land>,
    /// The Next / Previous change shortcuts as text, for the keymap they were made for.
    jump_keys: Option<(keymap::Keymap, [String; 2])>,
    last_shift: Option<Instant>,
    status: String,
    /// Why actions that waited for a save did not run, each with how often in a row it came:
    /// the last [`NOTICES_KEPT`] stay in the status bar until dismissed ([`App::notice`]).
    notices: Vec<(String, u32)>,
    /// How many older notices made room for those, shown as "+N older" until dismissed.
    notices_older: usize,
    /// Works out a repository's state for git actions waiting for a save, off this thread.
    stamp: StampFn,
    /// Dev check: `DROID_LITE_SHOT=out.png` saves a screenshot once indexing is done, then quits.
    shot: Option<(PathBuf, u32)>,
    refactor: Option<refactor_ui::Refactor>,
    undo: Option<refactor_ui::Undo>,
    watcher: Option<crate::watch::Watcher>,
    /// Disk changes being read and scanned on worker threads.
    disk_rx: Vec<Receiver<Vec<disk::DiskChange>>>,
    /// Paths the watcher's next batch reads again: a file of another kind whose tab opened from a
    /// worker's read, as a change since that read had no tab to go to.
    disk_recheck: Vec<PathBuf>,
    git: git_ui::GitState,
    /// The sidebar's Pull requests view.
    prs: prs_ui::PrsState,
    /// Current git branch of the project, shown in the toolbar.
    branch: Option<String>,
    /// Bumped when a build or a report reload may have changed previews and stability.
    outputs_gen: u64,
    /// Usage counts of the open file's declarations, for the links above them.
    decl_usages: Option<gutter::DeclUsages>,
    decl_usages_gen: u64,
    /// Android resources of the project (values, files, ids).
    res: crate::resources::Resources,
    res_rx: Option<Receiver<crate::resources::Resources>>,
    /// A file under `res/` changed: rescan resources.
    res_stale: bool,
    /// Library symbols from the Gradle cache.
    /// Shared with the worker that looks up library declarations.
    libs: std::sync::Arc<crate::libs::Libraries>,
    libs_rx: Option<Receiver<crate::libs::Libraries>>,
    /// Downloads of library and SDK sources for Go to declaration.
    fetches: libsrc_ui::Fetches,
    /// A Go to declaration (or a Find usages: true) waiting for the resolver's answer for its one
    /// name: (file, version, the name's start, find usages, the answer).
    /// A jump or Find usages waiting for the resolver: its navigation number, the file, version
    /// and name start it asked for, Find usages or not, and the answer.
    goto_pending: Option<(u64, PathBuf, u64, usize, bool, Receiver<crate::resolve::Res>)>,
    /// The navigation number: only the user's actions raise it (a command, a file opened, a caret
    /// move or edit, a tab change, a dialog, Esc, a project opened). A waiting jump keeps the
    /// number it started under; its late answer is dropped once the number moved on.
    nav: u64,
    /// The active file and the windows open over the editor when the number was last checked.
    nav_seen: (Option<PathBuf>, Dialogs),
    /// That answer, while the jump (or Find usages) it was asked for runs.
    one_res: Option<(PathBuf, u64, usize, crate::resolve::Res)>,
    /// A library Find usages under way: its call, when it started, and how its list came out.
    lib_usages_note: Option<(crate::resolve::LibCall, Instant, Receiver<libsrc_ui::UsagesState>)>,
    compose_view: Option<ComposeView>,
    previews: Previews,
    /// The Compose panel's structure sections (composables, UI tree, …) are shown; per project.
    show_structure: bool,
    ctx: Option<egui::Context>,
    keymap: Keymap,
    show_shortcuts: bool,
    /// What the Find tab lists, e.g. "References to `User`".
    found_title: String,
    frames: u64,
    find: Option<find::FindBar>,
    /// ⌘-hover usage lists by name: (index generation, result once counted).
    usages: HashMap<String, (u64, Option<Vec<FoundLine>>)>,
    /// Counts on their way: key, index generation asked at, where the answer arrives.
    usages_rx: Vec<(String, u64, Receiver<UsageCount>)>,
    /// The open tabs' texts last handed to the worker ([`App::open_texts`]).
    open_shared: HashMap<PathBuf, std::sync::Arc<str>>,
    /// Compile errors and warnings from the last Gradle run: file → (line, column, severity, message).
    build_problems: HashMap<PathBuf, Vec<(u32, u32, u8, String)>>,
    settings: comfort::Settings,
    /// The window had focus last frame (auto-save runs when it loses it).
    window_focused: bool,
    /// A close waits for the unsaved-edits choice ([`App::guard_close`]).
    close_asked: bool,
    /// That choice was made: the next close request goes through.
    close_ok: bool,
    /// "Keep my version (save)" was chosen: the window closes once those saves are written.
    close_after_saves: bool,
    /// The window was asked to close twice while saves were on their way: it quits now.
    quit_now: bool,
    /// Actions waiting for the saves on their way ([`App::settle_saves`]).
    after_saves: Vec<AfterSaves>,
    /// One of them runs now: asking for itself again goes through.
    running_after_saves: bool,
    /// Results of saves the save thread ([`saver`]) wrote, and how many are still on their way.
    save_tx: Sender<saver::SaveDone>,
    save_rx: Receiver<saver::SaveDone>,
    saves_pending: usize,
    /// ⌘S saves (file, text) to format once they are on disk, and the formatter's answers.
    format_next: Vec<(PathBuf, String)>,
    /// (project, file, text) waiting for the one format that runs.
    format_queue: std::collections::VecDeque<(PathBuf, PathBuf, String)>,
    formatting: bool,
    format_tx: Sender<format_save::Note>,
    format_rx: Receiver<format_save::Note>,
    /// A project switch that waits for the unsaved-edits choice ([`App::guard_switch`]).
    switch_to: Option<PathBuf>,
    /// Why "Keep a copy" could not keep a copy (shown in the Unsaved edits window).
    copy_error: Option<String>,
    /// The crash backup of unsaved edits.
    backup: backup::Backup,
    show_settings: bool,
    /// Hash of the last saved session, and when it was written.
    session_saved: (u64, Instant),
    /// File whose local history window is open.
    history_for: Option<PathBuf>,
    /// Last slow-frame report from the watchdog, shown in the status bar for a while.
    slow: Option<(String, Instant)>,
    perf: perf::Perf,
    tests: tests_ui::Tests,
    /// Which side panels are open (⌘1, ⌘9, ⌘4); focus mode hides all three.
    show_project: bool,
    show_right: bool,
    show_bottom: bool,
    /// The drawer and the right pane as last frame: which one opened last, for Esc.
    panes_seen: (bool, bool),
    /// The right pane opened after the drawer: Esc closes it first.
    right_newest: bool,
    /// The drawer as it was before the Review room opened it; Code puts it back.
    drawer_before_review: Option<bool>,
    /// A widget other than the editor had the keyboard focus when the last frame ended.
    field_focus: bool,
    /// The editor's focus id at the end of the last frame: a tab closed since still counts as the editor.
    editor_seen: Option<egui::Id>,
    focus: bool,
    toasts: Vec<toasts::Toast>,
    toast_seq: u64,
    /// The running Gradle task and when it started, for the note when it ends.
    gradle_started: Option<(String, Instant)>,
    fix_popup: Option<assist::FixPopup>,
    new_file_window: Option<assist::NewFile>,
    /// The picked build variant (`debug`, `freeRelease`…) and the app module's variants.
    variant: String,
    variants: Vec<String>,
    translations: translations::Translations,
    /// The declaration a rename started from, for the text search fallback.
    rename_target: Option<crate::usage::Target>,
    /// The ⌘-hover card's declaration: (file, offset, text version, index version) → target.
    /// Virtual devices for the device picker, read in the background on open and when it opens.
    avds: Vec<String>,
    avds_rx: Option<Receiver<Vec<String>>>,
    /// The Deep link window's text while it is open.
    deep_link: Option<String>,
    /// Bumped when the resources are scanned again, so views built from them refresh.
    res_gen: u64,
}

impl App {
    pub fn new(cc: &eframe::CreationContext, open: Option<PathBuf>) -> App {
        crate::theme::install_fonts(&cc.egui_ctx);
        let settings = comfort::Settings::load();
        let (save_tx, save_rx) = channel();
        let (format_tx, format_rx) = channel();
        settings.apply(&cc.egui_ctx);
        crate::theme::style(&cc.egui_ctx);
        let index = crate::index::Shared::default();
        // changes the worker cannot apply at the editor's priority wait for the next frame
        let wake = cc.egui_ctx.clone();
        index.on_wake(move || wake.request_repaint());
        let mut app = App {
            xref: xref::Xref::start(index.clone(), Some(cc.egui_ctx.clone())),
            project: None,
            tree: Vec::new(),
            tree_view: tree::View::default(),
            tree_filter: String::new(),
            locate: None,
            index,
            indexing: None,
            open_progress: Default::default(),
            lsp_tried: false,
            lsp_every_variant: false,
            stability: HashMap::new(),
            stability_rx: None,
            lsp: None,
            tabs: Vec::new(),
            manifest_view: Default::default(),
            readonly_paths: Default::default(),
            manifest_gen: 0,
            nosrc_cache: Default::default(),
            variants_cache: Default::default(),
            active: 0,
            history: Vec::new(),
            forward: Vec::new(),
            recent: Vec::new(),
            search: None,
            completion: None,
            gradle: None,
            gradle_task: "assembleDebug".into(),
            console: Vec::new(),
            build_done: None,
            found: Vec::new(),
            found_gen: 0,
            find_shown: Default::default(),
            find_rx: None,
            lsp_found: None,
            lsp_refs_off: false,
            usages_popup: None,
            logcat: Default::default(),
            run: Default::default(),
            capture: Default::default(),
            caret_pos: None,
            bottom: Bottom::Problems,
            right: Right::Compose,
            selected_composable: None,
            textures: HashMap::new(),
            shift_down: false,
            land_jump: None,
            jump_keys: None,
            last_shift: None,
            status: String::new(),
            notices: Vec::new(),
            notices_older: 0,
            stamp: crate::git::state_stamp,
            shot: std::env::var_os("DROID_LITE_SHOT").map(|p| (PathBuf::from(p), 0)),
            refactor: None,
            undo: None,
            watcher: None,
            disk_rx: Vec::new(),
            disk_recheck: Vec::new(),
            git: Default::default(),
            prs: Default::default(),
            branch: None,
            outputs_gen: 0,
            decl_usages: None,
            decl_usages_gen: 0,
            res: Default::default(),
            res_rx: None,
            res_stale: false,
            libs: Default::default(),
            libs_rx: None,
            fetches: Default::default(),
            lib_usages_note: None,
            goto_pending: None,
            nav: 0,
            nav_seen: (None, (None, [false; 5])),
            one_res: None,
            compose_view: None,
            previews: Previews::default(),
            show_structure: false,
            ctx: Some(cc.egui_ctx.clone()),
            keymap: load_setting("keymap").map_or(Keymap::Eclipse, |s| Keymap::from_name(&s)),
            show_shortcuts: false,
            found_title: String::new(),
            frames: 0,
            find: None,
            usages: HashMap::new(),
            usages_rx: Vec::new(),
            open_shared: HashMap::new(),
            build_problems: HashMap::new(),
            settings,
            window_focused: true,
            close_asked: false,
            close_ok: false,
            close_after_saves: false,
            quit_now: false,
            after_saves: Vec::new(),
            running_after_saves: false,
            save_tx,
            save_rx,
            saves_pending: 0,
            format_next: Vec::new(),
            format_queue: Default::default(),
            formatting: false,
            format_tx,
            format_rx,
            switch_to: None,
            copy_error: None,
            backup: Default::default(),
            show_settings: false,
            session_saved: (0, Instant::now()),
            history_for: None,
            slow: None,
            perf: Default::default(),
            tests: Default::default(),
            // the Code room starts with only the editor (B2-1); nothing of this is saved between starts
            show_project: false,
            show_right: false,
            show_bottom: false,
            panes_seen: (false, false),
            right_newest: false,
            drawer_before_review: None,
            field_focus: false,
            editor_seen: None,
            focus: false,
            toasts: Vec::new(),
            toast_seq: 0,
            gradle_started: None,
            fix_popup: None,
            new_file_window: None,
            variant: "debug".into(),
            variants: Vec::new(),
            translations: Default::default(),
            rename_target: None,
            avds: Vec::new(),
            avds_rx: None,
            deep_link: None,
            res_gen: 0,
        };
        if let Some(dir) = open.or_else(last_project) {
            app.open_project(&dir, &cc.egui_ctx);
        }
        if let Some(f) = std::env::var_os("DROID_LITE_OPEN") {
            app.open_file(Path::new(&f), None);
        }
        if std::env::var_os("DROID_LITE_BLAME").is_some() {
            app.git.show_column = true;
            app.right = Right::Changes;
            app.show_right = true;
        }
        if let Ok(q) = std::env::var("DROID_LITE_SEARCH") {
            app.search = Some(Search {
                query: q,
                ..Search::new(SearchKind::Class)
            });
        }
        app
    }

    /// Opens a project, unless that would drop edits: auto-save first writes what it writes on
    /// quit, then tabs still unsaved wait for a choice ([`App::guard_switch`]).
    fn open_project(&mut self, dir: &Path, ctx: &egui::Context) {
        if self.settings.autosave {
            self.autosave();
        }
        if self.unsaved_tabs().is_empty() {
            self.switch_project(dir, ctx);
        } else {
            self.switch_to = Some(dir.to_path_buf());
        }
    }

    /// Opens a project without blocking the window: listing files, indexing and reading the git
    /// branch run on a worker thread; `poll` installs the result. Unsaved edits of the old
    /// project's tabs go to local history first.
    fn switch_project(&mut self, dir: &Path, ctx: &egui::Context) {
        // a copy that cannot be kept keeps this project open, with the reason
        let failed = self.keep_copies(&self.unsaved_tabs());
        if !failed.is_empty() {
            self.switch_to = Some(dir.to_path_buf());
            self.copy_failed(failed);
            return;
        }
        self.switch_to = None;
        self.copy_error = None;
        self.drop_after_saves("another project opened");
        self.backups_kept(&[]);
        self.save_session(true); // also a change of the last second (the save waits a second)
        self.session_saved.0 = 0; // the next project's first save writes, also when it looks the same
        for t in std::mem::take(&mut self.tabs) {
            self.forget_tab(&t);
        }
        self.history.clear();
        self.forward.clear();
        self.recent.clear();
        // nothing the worker was doing for the old project answers here
        self.xref.cancel_all();
        self.xref.words.close();
        self.find_rx = None;
        self.lsp_found = None;
        self.usages.clear();
        self.usages_rx.clear();
        self.decl_usages = None;
        self.open_shared.clear();
        self.index.set(Index::default());
        self.manifest_view = Default::default();
        self.gradle = None; // Drop stops a running build of the old project
        self.compose_view = None;
        self.textures.clear();
        self.found.clear();
        self.found_gen += 1;
        self.console.clear();
        self.build_done = None;
        self.build_problems.clear(); // the old project's compiler errors are not this one's
        self.variants.clear(); // read again for the new project
        self.git = Default::default();
        self.prs.reset(); // a list or a checkout reply of the old project never shows here
        self.stability.clear();
        self.refactor = None;
        self.undo = None;
        self.lsp = None;
        self.lsp_tried = false;
        self.lsp_every_variant = false;
        self.watcher = None;
        self.project = None;
        self.tree.clear();
        let (tx, rx) = channel();
        self.perf.opening = Some(Instant::now());
        self.status = format!("Opening {}…", dir.display());
        let (dir, c, view) = (dir.to_path_buf(), ctx.clone(), self.tree_view);
        let progress = self.open_progress.clone();
        *progress.lock().unwrap_or_else(|e| e.into_inner()) = OpenProgress {
            name: dir.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned()),
            step: 0,
            files: 0,
            started: Some(Instant::now()),
        };
        let set = move |step: usize, files: Option<usize>| {
            let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
            p.step = step;
            if let Some(n) = files {
                p.files = n;
            }
        };
        std::thread::spawn(move || {
            let project = Project::open(&dir);
            set(1, Some(project.files.len()));
            let index = Index::build(&project.files);
            set(2, None);
            let branch = crate::git::branch(&project.root);
            set(3, None);
            let tree = tree::build(&project, view);
            set(4, None);
            let res = crate::resources::Resources::scan(&project.root);
            set(OPEN_STEPS.len(), None);
            let _ = tx.send((project, index, branch, tree, res));
            c.request_repaint();
        });
        self.indexing = Some(rx);
    }

    /// Installs a project opened in the background.
    fn project_ready(
        &mut self,
        project: Project,
        index: Index,
        branch: Option<String>,
        ctx: &egui::Context,
    ) {
        remember_project(&project.root);
        // The read-only contributors this project opened, remembered across sessions.
        self.readonly_paths = load_setting(&readonly_setting(&project.root))
            .map(|t| t.lines().map(PathBuf::from).collect())
            .unwrap_or_default();
        self.index.set(index);
        // the tabs' own symbols; one with text not analysed yet gets in when typing pauses
        for t in self.tabs.iter().filter(|t| t.dirty_since.is_none()) {
            self.index.put(t.path.clone(), t.syms.clone());
        }
        self.branch = branch;
        let code: Vec<PathBuf> = project.files.iter().filter(|f| is_code(f)).cloned().collect();
        self.xref.words.open(&project.root, code);
        self.reload_stability(&project, ctx);
        self.watcher = crate::watch::Watcher::start(&project.root, ctx.clone());
        self.status = format!(
            "Opened {} ({} modules, {} files, {} symbols, {} resources)",
            project.name,
            project.modules.len(),
            project.files.len(),
            self.index.read().symbol_count(),
            self.res.len()
        );
        self.project = Some(project);
        self.reset_lib_lookups();
        self.load_variants();
        self.load_avds(ctx);
        self.load_plugins(ctx);
        self.start_lib_index(ctx);
        let opened = self.recent.clone();
        if self.tabs.is_empty() {
            self.restore_session();
        }
        self.restore_recent(opened);
        self.recover_unsaved();
        if self.tabs.iter().any(|t| is_code(&t.path)) {
            self.start_lsp();
        }
    }

    /// kotlin-lsp is a JVM that can use gigabytes, so it starts only when a code file opens,
    /// with its heap capped (`DROID_LITE_LSP_HEAP`, default 2g). It runs a Gradle sync of the
    /// project as it starts, so only when Settings turn it on.
    fn start_lsp(&mut self) {
        if self.lsp_tried || !self.settings.lsp {
            return;
        }
        let (Some(p), Some(ctx)) = (&self.project, &self.ctx) else {
            return;
        };
        self.lsp_tried = true;
        let one = self.settings.lsp_one_variant && !self.lsp_every_variant;
        let variant = one.then_some(self.variant.as_str());
        self.lsp = Lsp::start(&p.root, ctx.clone(), &self.settings.lsp_heap, variant);
        if let Some(l) = self.lsp.as_mut() {
            for t in self.tabs.iter().filter(|t| is_code(&t.path)) {
                l.did_open(&t.path, &t.text);
            }
        }
    }

    /// The kotlin-lsp setting changed: On starts it for the open code files, Off stops it.
    fn lsp_switched(&mut self) {
        if !self.settings.lsp {
            self.lsp = None;
            self.lsp_tried = false;
            self.lsp_every_variant = false;
            self.lsp_found = None;
            self.tabs.iter_mut().for_each(|t| t.set_diagnostics(Vec::new()));
        } else if self.tabs.iter().any(|t| is_code(&t.path)) {
            self.start_lsp();
        }
    }

    fn reload_stability(&mut self, project: &Project, ctx: &egui::Context) {
        let dirs: Vec<PathBuf> = project.modules.iter().map(|m| m.dir.clone()).collect();
        let (tx, rx) = channel();
        let c = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(compose::load_reports(&dirs));
            c.request_repaint();
        });
        self.stability_rx = Some(rx);
    }

    fn open_file(&mut self, path: &Path, offset: Option<usize>) {
        self.open_file_text(path, offset, None);
    }

    /// Like `open_file`. `text` is the file's content, already read by a worker; it is used only
    /// when a new tab opens and dropped when the tab exists.
    fn open_file_text(&mut self, path: &Path, offset: Option<usize>, text: Option<Preread>) {
        // the user went elsewhere: a jump still waiting does not pull them back
        self.nav += 1;
        self.land_file(path, offset, text);
    }

    /// [`App::open_file_text`] without raising `nav`: the end of a read the jump waited for, whose
    /// kotlin-lsp answer (asked for the same jump) may still come, as after a direct open.
    fn land_file(&mut self, path: &Path, offset: Option<usize>, text: Option<Preread>) {
        if let Some(t) = self.tabs.get(self.active) {
            push_capped(&mut self.history, (t.path.clone(), t.cursor));
            self.forward.clear();
        }
        self.show_file_text(path, offset, text);
        self.nav_seen.0 = self.tabs.get(self.active).map(|t| t.path.clone());
    }

    /// Opens or focuses a tab without touching the back/forward history.
    fn show_file(&mut self, path: &Path, offset: Option<usize>) {
        self.show_file_text(path, offset, None);
    }

    fn show_file_text(&mut self, path: &Path, offset: Option<usize>, read: Option<Preread>) {
        self.select_merged_manifest(None);
        if let Some(i) = self.tabs.iter().position(|t| t.path == path) {
            self.active = i;
        } else {
            if libs_ui::is_binary_archive(path) {
                self.status = format!("{} has no sources to show (binary only)", path.display());
                return;
            }
            let readonly_hint = read.as_ref().map(|r| r.readonly);
            let text = if let Some(read) = read {
                Some(read.text)
            } else if crate::libs::is_archive_path(path) {
                crate::libs::read_entry(path).or_else(|| self.fetches.stub_text(path))
            } else if !crate::project::indexed_kind(path) {
                match read_other(path) {
                    Ok(text) => Some(text),
                    Err(why) => {
                        self.status = why;
                        return;
                    }
                }
            } else {
                std::fs::read_to_string(path).ok()
            };
            let Some(text) = text else {
                self.status = format!("Cannot read {}", path.display());
                return;
            };
            // A worker that read the file also decided whether it is protected; otherwise it is
            // decided here. Library and archive sources stay read-only either way.
            let protected = readonly_hint.unwrap_or_else(|| self.write_protected(path));
            let mut tab = Tab::open(path, text);
            tab.readonly |= protected;
            tab.reanalyse();
            if let Some(l) = self.lsp.as_mut().filter(|_| is_code(path)) {
                l.did_open(path, &tab.text);
            }
            let start_lsp = is_code(path) && !self.lsp_tried;
            self.tabs.push(tab);
            self.active = self.tabs.len() - 1;
            if start_lsp {
                self.start_lsp();
            }
        }
        // only a file shown in a tab is recent (Android Studio's editor history)
        self.recent.retain(|p| p != path);
        self.recent.insert(0, path.to_path_buf());
        self.recent.truncate(MAX_RECENT);
        let tab = &mut self.tabs[self.active];
        tab.goto = Some(offset.unwrap_or(tab.cursor));
    }

    /// After a chosen hit opened: a library hit with no offset ([`libs_ui::lib_hit`]) goes to its
    /// declaration, a `line:col` of the query to that line.
    fn after_open(&mut self, path: &Path, at: usize, name: &str, line: Option<(usize, usize)>) {
        if at == 0 {
            self.goto_lib_decl(path, name);
        }
        if let Some((line, col)) = line
            && let Some(t) = self.tabs.get_mut(self.active).filter(|t| t.path == path)
        {
            t.goto = edit::line_offset(&t.text, &format!("{line}:{col}"));
        }
    }

    fn back(&mut self) {
        if let Some((p, o)) = self.history.pop() {
            if let Some(t) = self.tabs.get(self.active) {
                self.forward.push((t.path.clone(), t.cursor));
            }
            self.show_file(&p, Some(o));
        }
    }

    fn fwd(&mut self) {
        if let Some((p, o)) = self.forward.pop() {
            if let Some(t) = self.tabs.get(self.active) {
                push_capped(&mut self.history, (t.path.clone(), t.cursor));
            }
            self.show_file(&p, Some(o));
        }
    }

    fn save(&mut self) {
        if self.save_tab_at(self.active, false) {
            self.format_after_save();
        }
    }

    /// Whether the editor must not write `path`: see [`crate::manifest::protected`]. Checked at
    /// every write, because the file can change into a symlink after the tab opened.
    fn write_protected(&self, path: &Path) -> bool {
        crate::manifest::protected(self.project.as_ref().map(|p| p.root.as_path()), path)
            || (!self.readonly_paths.is_empty()
                && std::fs::canonicalize(path).is_ok_and(|c| self.readonly_paths.contains(&c)))
    }

    /// Writes the active tab on the save thread: see [`App::save_tab_at`].
    fn save_tab(&mut self, auto: bool) {
        self.save_tab_at(self.active, auto);
    }

    /// Writes tab `index` on the save thread ([`saver`]); [`App::poll_saves`] applies the
    /// result. `auto` (auto-save) never writes over a file that changed on disk since it was
    /// loaded or saved here, nor brings back one deleted meanwhile, even before the watcher
    /// reports it: the tab gets the changed-on-disk bar instead. Returns whether the save was
    /// queued: a read-only or protected file is never written, and neither is one whose
    /// changed-on-disk bar is up, until Reload from disk or Keep mine is chosen.
    fn save_tab_at(&mut self, index: usize, auto: bool) -> bool {
        if self.refuse_during_checkout() {
            return false;
        }
        self.settle(true);
        let protected = self
            .tabs
            .get(index)
            .is_some_and(|tab| self.write_protected(&tab.path));
        let Some(tab) = self.tabs.get(index) else {
            return false;
        };
        if tab.readonly || protected {
            self.status = "Library sources are read-only".into();
            return false;
        }
        // The file changed on disk while this tab has unsaved edits: every save path (⌘S,
        // autosave, the merged view's Save) stops until Reload from disk or Keep mine is chosen.
        if tab.disk_changed {
            self.status = format!(
                "{} changed on disk: choose Reload from disk or Keep mine before saving",
                tab.path.display()
            );
            return false;
        }
        let job = saver::SaveJob {
            path: tab.path.clone(),
            text: tab.text.clone(),
            saved: tab.saved.clone(),
            dirty: tab.dirty(),
            auto,
        };
        // The merged view was resolved from the old file: its links are off until a new load
        // (again when the write lands, for a load that starts meanwhile).
        self.manifest_view.invalidate(&job.path);
        let (tx, ctx) = (self.save_tx.clone(), self.ctx.clone());
        self.saves_pending += 1;
        saver::run(move || {
            let outcome = std::panic::catch_unwind(|| saver::save(&job, write_atomic))
                .unwrap_or_else(|_| saver::Outcome::Failed("Save failed: internal error".into()));
            let _ = tx.send(saver::SaveDone {
                path: job.path,
                text: job.text,
                outcome,
            });
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
        true
    }

    /// Applies the saves the save thread finished, in the order they were made.
    fn poll_saves(&mut self) {
        while let Ok(d) = self.save_rx.try_recv() {
            self.saves_pending = self.saves_pending.saturating_sub(1);
            let written = d.outcome == saver::Outcome::Written;
            let path = d.path.clone();
            // a tab closed meanwhile (or another project) gets the status only
            let tab = self.tabs.iter_mut().find(|t| t.path == d.path);
            match d.outcome {
                saver::Outcome::Written => {
                    self.git.changes_stale = true;
                    if let Some(tab) = tab {
                        tab.saved = d.text.clone();
                        tab.disk_changed = false;
                        tab.deleted = false;
                        tab.unreadable = None;
                        if !self.previews.saved.contains(&d.path) {
                            self.previews.saved.push(d.path.clone());
                        }
                        // the tab's symbols, read when typing paused, are those of the saved text:
                        // no second read here. Typed on since (or not analysed yet): the index
                        // gets the newer text when typing pauses.
                        if tab.text == d.text && tab.dirty_since.is_none() {
                            self.index.put(d.path.clone(), tab.syms.clone());
                        }
                        if let Some(l) = self.lsp.as_mut() {
                            l.did_save(&d.path);
                        }
                    }
                    self.status = format!("Saved {}", d.path.display());
                    // The merged view was resolved from the old file: its links are off until a
                    // new load.
                    self.manifest_view.invalidate(&d.path);
                    // a build file may set another compileSdk: read again at the next lookup
                    if d.path
                        .extension()
                        .is_some_and(|e| e == "gradle" || e == "kts" || e == "toml")
                    {
                        self.fetches.forget_compile_sdk();
                    }
                }
                saver::Outcome::DiskChanged(s) => {
                    if let Some(tab) = tab {
                        tab.disk_changed = true;
                    }
                    self.status = s;
                }
                saver::Outcome::Deleted(s) => {
                    if let Some(tab) = tab {
                        tab.deleted = true;
                    }
                    self.status = s;
                }
                saver::Outcome::Failed(s) => self.status = s,
            }
            self.format_saved(&path, &d.text, written);
            // the merged view's Save reports its batch once the last of it landed
            self.manifest_save_done(&path, written);
        }
        self.run_after_saves();
    }

    /// Runs the first action waiting for the saves once they all landed, checked against the
    /// texts and the repository as they are now, after the action before it ran. One per call:
    /// the next frame takes the next. A git action waits for the repository's state, worked out
    /// off this thread; a state moved by the action that ran just before it counts as its own
    /// (`git add .` then `git commit`), and so do texts it changed (a revert). Order wins over
    /// speed: an action behind a git action waits until that one ran or was dropped, also when
    /// it is not a git action itself.
    fn run_after_saves(&mut self) {
        if self.saves_pending > 0 {
            return;
        }
        let ctx = self.ctx.clone();
        let Some(front) = self.after_saves.first() else {
            return;
        };
        // a git action that runs moves on those asked for in the state it ran in: theirs are
        // all in first. Only a git action waits for them.
        if front.git.is_some()
            && !self
                .after_saves
                .iter_mut()
                .filter_map(|a| a.git.as_mut())
                .all(|g| g.asked.poll().is_some())
        {
            return; // a frame is asked for when they are in
        }
        let a = &mut self.after_saves[0];
        let mut state = None;
        if let Some(g) = &mut a.git {
            let stamp = self.stamp;
            let now = g
                .now
                .get_or_insert_with(|| Stamp::start(&g.root, ctx.clone(), stamp));
            if now.poll().is_none() {
                return; // a frame is asked for when it is in
            }
            // a git command ran while it was worked out: worked out again
            if now.moved() {
                g.now = Some(Stamp::start(&g.root, ctx.clone(), stamp));
                return;
            }
            let now = now.poll().cloned().flatten();
            let asked = (!g.asked.moved()).then(|| g.asked.poll().cloned().flatten());
            state = Some((asked, now));
        }
        let a = self.after_saves.remove(0);
        let revs = self.tab_revs();
        let why = if let Some(p) = text_changed(&a.revs, &revs) {
            Some(format!("{} changed meanwhile", short_name(p)))
        } else {
            match &state {
                Some((None, _)) => Some("git ran meanwhile".to_string()),
                Some((Some(None), _) | (_, None)) => Some("git did not answer".to_string()),
                Some((Some(Some(asked)), Some(now))) if asked != now => {
                    Some("the branch or the staged files changed meanwhile".to_string())
                }
                _ => None,
            }
        };
        match why {
            Some(why) => {
                let line = format!("{} did not run: {why}", a.what);
                self.status = line.clone();
                self.notice(line);
            }
            None => {
                let root = a.git.as_ref().map(|g| g.root.clone());
                self.running_after_saves = true;
                (a.run)(self);
                self.running_after_saves = false;
                // texts it changed count as the ones those after it were asked for with; the
                // files they write that are still not open stay so
                let left = self.tab_revs();
                if left != revs {
                    for b in &mut self.after_saves {
                        if text_changed(&b.revs, &revs).is_none() {
                            let closed = b.revs.iter().filter(|(p, was)| {
                                was.is_none() && !left.iter().any(|(q, ..)| q == p)
                            });
                            b.revs = closed
                                .cloned()
                                .chain(left.iter().map(|(p, r, _)| (p.clone(), Some(*r))))
                                .collect();
                        }
                    }
                }
                // a git action asked for in the state this one ran in is checked against the
                // state it left
                if let (Some(root), Some((_, Some(ran_in)))) = (root, state) {
                    for b in &mut self.after_saves {
                        if let Some(g) = &mut b.git
                            && g.root == root
                            && !g.asked.moved()
                            && g.asked.poll().is_some_and(|s| s.as_ref() == Some(&ran_in))
                        {
                            g.asked = Stamp::start(&root, ctx.clone(), self.stamp);
                        }
                    }
                }
            }
        }
        // one at a time: the next is checked against what this one left
        if !self.after_saves.is_empty()
            && let Some(c) = &ctx
        {
            c.request_repaint();
        }
    }

    /// The open tabs' files, text versions and whether they have unsaved typing. Read after
    /// [`App::settle`]: a version then changes only when a text does.
    fn tab_revs(&self) -> Vec<(PathBuf, u64, bool)> {
        self.tabs
            .iter()
            .map(|t| (t.path.clone(), t.rev, t.dirty()))
            .collect()
    }

    /// The file of `paths` open with unsaved typing, if one is: an action writing it on disk
    /// would leave the tab behind, and its next save would take the change away.
    fn unsaved_tab<'a>(&self, paths: impl IntoIterator<Item = &'a Path>) -> Option<&'a Path> {
        paths
            .into_iter()
            .find(|p| self.tabs.iter().any(|t| t.path == *p && t.dirty()))
    }

    /// Drops every action waiting for the saves (another project, a branch checked out), with
    /// `why` in the status bar.
    pub(super) fn drop_after_saves(&mut self, why: &str) {
        if self.after_saves.is_empty() {
            return;
        }
        let names: Vec<String> = self.after_saves.drain(..).map(|a| a.what).collect();
        self.status = format!("{} will not run: {why}", names.join(", "));
        self.notice(self.status.clone());
    }

    /// Keeps `line` in the status bar until dismissed: one seen already moves to the end with
    /// its count up, and only the last [`NOTICES_KEPT`] stay: the others are counted.
    fn notice(&mut self, line: String) {
        let n = match self.notices.iter().position(|(l, _)| *l == line) {
            Some(i) => self.notices.remove(i).1 + 1,
            None => 1,
        };
        self.notices.push((line, n));
        if self.notices.len() > NOTICES_KEPT {
            self.notices.remove(0);
            self.notices_older += 1;
        }
    }

    /// Waits until the states the waiting git actions were asked for in are in (tests: before
    /// the repository is changed behind their back).
    #[cfg(test)]
    fn wait_asked(&mut self) {
        for g in self.after_saves.iter_mut().filter_map(|a| a.git.as_mut()) {
            g.asked.wait();
        }
    }

    /// Waits for every save sent so far and applies them, and runs the actions that waited for
    /// them (tests).
    #[cfg(test)]
    fn wait_saves(&mut self) {
        loop {
            saver::wait();
            self.poll_saves();
            if self.saves_pending > 0 {
                continue;
            }
            if self.after_saves.is_empty() {
                return;
            }
            for g in self.after_saves.iter_mut().filter_map(|a| a.git.as_mut()) {
                g.asked.wait();
                if let Some(now) = &mut g.now {
                    now.wait();
                }
            }
        }
    }

    fn close_tab(&mut self, i: usize) {
        // ⌘S then ⌘W: the save on its way decides whether edits are left
        if let Some(t) = self.tabs.get(i).filter(|t| t.dirty()) {
            let p = t.path.clone();
            let again = move |a: &mut App| {
                if let Some(i) = a.tabs.iter().position(|t| t.path == p) {
                    a.close_tab(i);
                }
            };
            let what = format!("Close {}", short_name(&t.path));
            let key = format!("close {}", t.path.display());
            if !self.settle_saves_keyed(&key, &what, again) {
                return;
            }
        }
        if i < self.tabs.len() {
            // a deleted file's tab closes like Android Studio's: ⌘S would bring the file back
            if self.tabs[i].dirty() && !self.tabs[i].deleted {
                self.status = format!(
                    "{} has unsaved changes: save (⌘S) or revert first",
                    self.tabs[i].path.display()
                );
                return;
            }
            // its edits stay in local history, or the tab stays open
            let t = &self.tabs[i];
            if t.dirty()
                && let Err(e) = comfort::record_text(&t.path, t.text.as_bytes())
            {
                self.status = comfort::copy_failed(&t.path, &e);
                return;
            }
            let t = self.tabs.remove(i);
            self.forget_tab(&t);
            self.active = self.active.min(self.tabs.len().saturating_sub(1));
        }
    }

    /// Frees what a closed tab left behind: the editor's undo history in egui memory, the LSP
    /// document, and a merged manifest view opened from it (its load is dropped, which cancels it).
    fn forget_tab(&mut self, t: &Tab) {
        if self.manifest_view.is_selected(&t.path) {
            self.select_merged_manifest(None);
        }
        // must match the editor's TextEdit id
        let id = egui::Id::unique(("editor", &t.path));
        if let Some(ctx) = &self.ctx {
            ctx.data_mut(|d| d.remove::<egui::text_edit::TextEditState>(id));
        }
        if let Some(l) = self.lsp.as_mut() {
            l.did_close(&t.path);
        }
        if self
            .compose_view
            .as_ref()
            .is_some_and(|v| v.key.0 == t.path)
        {
            self.compose_view = None;
        }
    }

    /// Drops the active tab's edits; they stay in local history (else they stay in the tab).
    fn revert(&mut self) {
        // ⌘S then Revert: the save lands first, so it is what the tab goes back to
        let Some(p) = self.tabs.get(self.active).map(|t| t.path.clone()) else {
            return;
        };
        let what = format!("Revert {}", short_name(&p));
        let key = format!("revert {}", p.display());
        let again = move |a: &mut App| {
            if let Some(i) = a.tabs.iter().position(|t| t.path == p) {
                let active = std::mem::replace(&mut a.active, i);
                a.revert();
                a.active = active;
            }
        };
        if !self.settle_saves_keyed(&key, &what, again) {
            return;
        }
        if let Some(t) = self.tabs.get_mut(self.active) {
            if t.dirty()
                && let Err(e) = comfort::record_text(&t.path, t.text.as_bytes())
            {
                self.status = comfort::copy_failed(&t.path, &e);
                return;
            }
            t.text = t.saved.clone();
            t.reanalyse();
        }
    }

    fn word_at_cursor(&self) -> Option<(String, usize)> {
        let t = self.tabs.get(self.active)?;
        let (a, b) = word_bounds(&t.text, t.cursor);
        (a < b).then(|| (t.text[a..b].to_string(), a))
    }

    fn goto_definition(&mut self) {
        if self.goto_manifest_source() {
            return;
        }
        self.settle(true);
        self.cancel_lib_jump(); // a jump still waiting for a download is replaced by this one
        self.goto_pending = None;
        let Some((word, at)) = self.word_at_cursor() else {
            return;
        };
        let path = self.tabs[self.active].path.clone();
        if self.goto_android_reference(&word, at) {
            return;
        }
        if self.wait_for_resolver(&word, at, false) {
            return;
        }
        let tab = &self.tabs[self.active];
        if self.one_res.is_none()
            && let Some(call) = self.xref.for_file(&path, tab.rev).and_then(|r| r.chains.get(&at))
        {
            self.goto_lib_call(call.clone(), at);
            return;
        }
        // what the name means here, from the worker's reading of the file; until that is ready,
        // the declarations of that name, imported and nearby ones first
        let defs = match self.resolved_at(at) {
            Some(crate::resolve::Res::Decls(v)) => v.iter().filter_map(|d| self.decl_hit(d)).collect(),
            Some(crate::resolve::Res::Local(o)) => {
                self.open_file(&path, Some(o));
                return;
            }
            // a member of a library or SDK type: its exact declaration there, never a project
            // declaration that only shares the name
            Some(crate::resolve::Res::Lib(call)) => {
                self.goto_lib_call(call, at);
                return;
            }
            _ => self.visible_definitions(&word, &path, at, false),
        };
        self.goto_defs(word, path, at, defs);
    }

    /// Raises the navigation number for what the user did outside a command: another active tab
    /// (a click, a key, a session restore), a window opened over the editor or replaced by another
    /// (by a key or a click), Esc.
    fn track_nav(&mut self, ctx: &egui::Context) {
        let seen = (self.tabs.get(self.active).map(|t| t.path.clone()), self.dialogs());
        let opened = seen.1 != self.nav_seen.1 && (seen.1.0.is_some() || seen.1.1.contains(&true));
        if seen.0 != self.nav_seen.0 || opened || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.nav += 1;
        }
        self.nav_seen = seen;
    }

    fn dialogs(&self) -> Dialogs {
        (
            self.search.as_ref().map(|s| s.kind),
            [
                self.show_settings,
                self.show_shortcuts,
                self.refactor.is_some(),
                self.history_for.is_some(),
                self.usages_popup.is_some(),
            ],
        )
    }

    /// A waiting Go to declaration or Find usages: run with the resolver's answer for its one
    /// name; dropped once the user moved on (see `nav`) or a newer question came.
    fn poll_goto_pending(&mut self, ctx: &egui::Context) {
        let Some((nav, path, rev, at, refs, rx)) = self.goto_pending.take() else {
            return;
        };
        if nav != self.nav {
            // the user moved on: the answer is for something else
            if self.status.starts_with("Reading `") {
                self.status.clear();
            }
            return;
        }
        match rx.try_recv() {
            // the file was reloaded from disk meanwhile: the answer is for text that is gone
            Ok(_) if !self.tabs.get(self.active).is_some_and(|t| t.path == path && t.rev == rev) => {
                if self.status.starts_with("Reading `") {
                    self.status.clear();
                }
            }
            Ok(res) => {
                // run it with this answer (it does not ask again)
                self.one_res = Some((path, rev, at, res));
                if refs {
                    self.find_references(ctx);
                } else {
                    self.goto_definition();
                }
                self.one_res = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                self.goto_pending = Some((nav, path, rev, at, refs, rx));
            }
            // a newer question replaced it, or the project closed
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                if self.status.starts_with("Reading `") {
                    self.status.clear();
                }
            }
        }
    }

    /// A member name (`x.name`), or for Find usages any name that may be a local one, in a project
    /// source the resolver has not read in this version yet: the name alone could be any class's
    /// member (a project function of the same name), so the resolver answers for this one name
    /// first (it does not wait for the file's whole pass). True when the jump (or Find usages)
    /// waits for that answer.
    fn wait_for_resolver(&mut self, word: &str, at: usize, refs: bool) -> bool {
        let Some(t) = self.tabs.get(self.active) else {
            return false;
        };
        let read = self.xref.for_file(&t.path, t.rev).is_some()
            || self.one_res.as_ref().is_some_and(|(p, r, a, _)| *p == t.path && *r == t.rev && *a == at);
        let resolved_here = !t.readonly
            && t.path
                .extension()
                .is_some_and(|e| e == "kt" || e == "java" || e == "kts")
            && self.project.as_ref().is_some_and(|p| p.files.contains(&t.path));
        if read || !resolved_here {
            return false;
        }
        // (a declaration the index knows is not a local name)
        let maybe_local = || {
            let index = self.index.read();
            let file = index.files.get(&t.path);
            !file.is_some_and(|f| f.decls.iter().any(|d| d.offset == at))
        };
        if !t.text[..at].trim_end().ends_with('.') && !(refs && maybe_local()) {
            return false;
        }
        let (path, rev) = (t.path.clone(), t.rev);
        let open: HashMap<PathBuf, std::sync::Arc<str>> = self
            .tabs
            .iter()
            .map(|t| (t.path.clone(), std::sync::Arc::from(t.text.as_str())))
            .collect();
        let (tx, rx) = channel();
        self.xref.resolve_one(path.clone(), open, at, !refs, move |res| {
            #[cfg(test)]
            hold::wait(&hold::RESOLVE);
            let _ = tx.send(res);
        });
        self.goto_pending = Some((self.nav, path, rev, at, refs, rx));
        self.status = format!("Reading `{word}`…");
        true
    }

    /// The declarations of `word` by name (imported and nearby ones first): for a call through a
    /// project class's library supertype that the library does not declare (a project or standard
    /// library function).
    pub(super) fn goto_named(&mut self, word: String, path: PathBuf, at: usize) {
        // the library call this follows was the resolver's answer for this version of the file
        let defs = self.visible_definitions(&word, &path, at, true);
        self.goto_defs(word, path, at, defs);
    }

    /// The project declarations of `word` that the use at `at` of `path` can see, once the resolver
    /// has read this version of the file, or `resolved` says the caller had its answer (before that,
    /// and in a comment or a string, all of them, as the name alone gives them): none that is private
    /// in another file (kept: a `private val` constructor property, whose modifier the index does
    /// not hold and which is also a parameter any file may name in a call; a private Java field,
    /// which Lombok may give an accessor; a Kotlin top-level private class used from a Java file of
    /// its package, where the JVM makes it package-private), and in a Kotlin file no member of
    /// another file's class as `@Name` (a type), nor on an exact import line into no project
    /// package (a library's).
    fn visible_definitions(&self, word: &str, path: &Path, at: usize, resolved: bool) -> Vec<Hit> {
        let index = self.index.read();
        let defs = index.definitions(word, path);
        let Some(t) = self.tabs.get(self.active).filter(|t| t.path == path) else {
            return defs;
        };
        let read = resolved
            || self.xref.for_file(&t.path, t.rev).is_some()
            || self.one_res.as_ref().is_some_and(|(p, r, a, _)| *p == t.path && *r == t.rev && *a == at);
        if !read {
            return defs;
        }
        let place = typing::place_of(&t.text, at);
        if place == typing::Place::Free {
            return defs;
        }
        let kotlin = path.extension().is_some_and(|e| e == "kt" || e == "kts");
        let member_ruled_out = |f: &crate::kotlin::FileSyms, d: &crate::kotlin::Decl| match &place {
            _ if !kotlin => false,
            typing::Place::Annotation => !d.kind.is_type(),
            // an import into a library's packages (`kotlin.test.Test`) names no project member; one
            // into a project package (or a default-package name), or while the project is still
            // being indexed (its package may not be known yet), may name any: not judged
            typing::Place::Import(written) => {
                self.indexing.is_none()
                    && !f.package.is_empty()
                    && !index.files.iter().any(|(p, g)| {
                        // nothing imports from a build script (`.kts`)
                        if p.extension().is_some_and(|e| e == "kts") {
                            return false;
                        }
                        if g.package.is_empty() {
                            // a default-package name an import starts with (`import Actions.refresh`)
                            let first = written.split('.').next().unwrap_or("");
                            return g.decls.iter().any(|d| d.name.trim_matches('`') == first);
                        }
                        // the scanner keeps backticks (``package `demo` ``)
                        let package = g.package.replace('`', "");
                        written.strip_prefix(&*package).is_some_and(|r| r.is_empty() || r.starts_with('.'))
                    })
            }
            typing::Place::Free | typing::Place::Other => false,
        };
        let package = index.files.get(path).map(|u| u.package.as_str());
        defs.into_iter()
            .filter(|h| {
                h.path == path
                    || index
                        .files
                        .get(&h.path)
                        .and_then(|f| f.decls.iter().find(|d| d.offset == h.offset).map(|d| (f, d)))
                        .is_none_or(|(f, d)| {
                            let lombok = d.kind == crate::kotlin::Kind::Property
                                && h.path.extension().is_some_and(|e| e == "java");
                            let jvm_package_private = !kotlin
                                && d.has_modifier("private")
                                && d.kind.is_type()
                                && d.kind != crate::kotlin::Kind::TypeAlias
                                && d.container.is_none()
                                && h.path.extension().is_some_and(|e| e == "kt")
                                && package.is_none_or(|p| same_package(p, &f.package));
                            (lombok || jvm_package_private || !d.has_modifier("private"))
                                && !(d.container.is_some() && member_ruled_out(f, d))
                        })
            })
            .collect()
    }

    /// Opens `defs` for `word` at `at` of `path`: one opens, several go to the picker, none looks in
    /// the libraries; on the declaration itself, its usages.
    fn goto_defs(&mut self, word: String, path: PathBuf, at: usize, defs: Vec<Hit>) {
        // ⌘-click on the declaration itself lists where it is used, like Android Studio
        if defs.iter().any(|d| d.path == path && d.offset == at)
            && let Some(ctx) = self.ctx.clone()
        {
            let (bottom, shown, focus) = (self.bottom, self.show_bottom, self.focus);
            self.find_references(&ctx);
            // the dropdown shows them; the Find panel stays one click away
            (self.bottom, self.show_bottom, self.focus) = (bottom, shown, focus);
            self.usages_popup = Some(UsagesPopup {
                word,
                pos: self.caret_pos.unwrap_or(egui::pos2(200.0, 200.0)),
                selected: 0,
                decl: (path, at),
                frame: self.frames,
                settled: false,
            });
            return;
        }
        // kotlin-lsp is asked after the project's answer opened: that open is not the user moving on
        let lsp_at = lsp::position(&self.tabs[self.active].text, at);
        match defs.len() {
            // not in the project: a library class or function
            0 => {
                let found: Vec<Hit> = self
                    .libs
                    .named(&word)
                    .map(|s| libs_ui::lib_hit(s, 0))
                    .collect();
                match found.len() {
                    0 => {
                        self.status = format!(
                            "No declaration found for `{word}` in the project or its libraries"
                        )
                    }
                    1 if libs_ui::is_binary_archive(&found[0].path) => {
                        // a name guess: the stub opens only when the file imports it or shares its package
                        let s = self.libs.named(&word).next().cloned();
                        // after a dot the name may be a member of the receiver, which wins and is not
                        // listed here (`x.toString()` beside an imported extension)
                        let text = &self.tabs[self.active].text;
                        let member_call = typing::member_call(text, at);
                        let syms = &self.tabs[self.active].syms;
                        // what every Kotlin file imports on the JVM without an import line
                        const KOTLIN_DEFAULT: [&str; 10] = ["kotlin", "kotlin.annotation", "kotlin.collections",
                            "kotlin.comparisons", "kotlin.io", "kotlin.ranges", "kotlin.sequences", "kotlin.text",
                            "kotlin.jvm", "java.lang"];
                        let kotlin = path.extension().is_some_and(|e| e == "kt" || e == "kts");
                        match s.filter(|s| {
                            *syms.package == *s.package
                                || kotlin && KOTLIN_DEFAULT.contains(&&*s.package)
                                || syms.imports.iter().any(|i| {
                                    let rest = match &*s.package {
                                        "" => Some(&**i),
                                        p => i.strip_prefix(p).and_then(|r| r.strip_prefix('.')),
                                    };
                                    rest.is_some_and(|r| r == word || r == "*")
                                })
                        }) {
                            // a function listed by two archives may sit in another facade in each
                            Some(s) if s.kind.is_type() || !member_call && !self.libs.ambiguous(&s.qualified()) => {
                                self.open_class_stub(s.archive.to_path_buf(), s.package.to_string(), word, s.kind.is_type())
                            }
                            _ => self.status = format!("`{word}`: {} (no sources downloaded)", found[0].detail),
                        }
                    }
                    1 => {
                        let Hit { path, name, .. } = found.into_iter().next().unwrap();
                        if !self.open_lib_later(&path, 0, &name, None) {
                            self.open_file(&path, None);
                            self.goto_lib_decl(&path, &name);
                        }
                    }
                    n => self.pick(format!("`{word}` in {n} libraries"), found),
                }
            }
            1 => self.open_file(&defs[0].path.clone(), Some(defs[0].offset)),
            _ => {
                self.pick(format!("Declarations of `{word}`"), defs);
            }
        }
        let nav = self.nav;
        if let Some(l) = self.lsp.as_mut().filter(|l| l.ready) {
            l.definition(&path, lsp_at.0, lsp_at.1, nav);
        }
    }

    /// Find References: kotlin-lsp when it runs, else every code reference in the project
    /// (Kotlin/Java/Gradle scripts by token, so strings and comments are skipped) plus XML files
    /// such as layouts and the manifest.
    fn find_references(&mut self, ctx: &egui::Context) {
        let Some((word, at)) = self.word_at_cursor() else {
            self.status = "Put the cursor on a name to find its references".into();
            return;
        };
        self.goto_pending = None;
        // the last edit goes to the resolver now (it may be what this search waits for)
        self.settle(true);
        if self.wait_for_resolver(&word, at, true) {
            return;
        }
        self.found_title = format!("References to `{word}`");
        self.open_bottom(Bottom::Find);
        self.lsp_found = None;
        // The project search always runs: kotlin-lsp answers empty or with one file while it
        // still imports a big Gradle project. Its answer is merged in when it comes.
        // a newer search: an older library search stops and no longer runs again after a
        // download
        self.fetches.usages_again = None;
        self.lib_usages_note = None;
        self.fetches
            .usages_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.lsp_refs_off = false;
        match self.resolved_at(at) {
            // a library member: the same library call elsewhere, and its source fetched for the
            // declaration (as Go to declaration does); a name only taken for an inherited one
            // (it may be the project's) is searched by name like before
            Some(crate::resolve::Res::Lib(call)) if !call.fallback => {
                self.found_title =
                    format!("References to `{}.{}` (library)", call.class, call.member);
                self.search_lib_usages(call.clone(), ctx);
                self.fetch_lib_source(call);
            }
            Some(crate::resolve::Res::Local(o)) => {
                let path = self.tabs[self.active].path.clone();
                self.search_usages(word, vec![(path, o)], ctx);
            }
            _ => match (self.object_member_place(at), self.ref_targets(at)) {
                (Some(own), _) => {
                    self.lsp_refs_off = true;
                    self.search_project(word, true, None, Some(own), ctx)
                }
                (_, t) if !t.is_empty() => self.search_usages(word, t, ctx),
                _ => {
                    let target = self.usage_target(at);
                    self.search_project(word, true, target, None, ctx);
                }
            },
        }
        // kotlin-lsp would list the interface's usages too; a late answer to an older search
        // is not merged into this one either
        let off = self.lsp_refs_off;
        if let Some(l) = self.lsp.as_mut().filter(|l| l.ready && !off) {
            let t = &self.tabs[self.active];
            let (line, col) = lsp::position(&t.text, at);
            l.references(&t.path, line, col);
        }
    }

    /// For a name declared at `at` right in an `object :` expression's body that the file's
    /// declarations do not know: only that declaration
    /// ([`crate::resolve::FileInfo::object_member_decl`]). The resolver may even take it for a
    /// same-named member of the class around it.
    fn object_member_place(&self, at: usize) -> Option<(PathBuf, Vec<usize>)> {
        let t = self.tabs.get(self.active)?;
        matches!(t.path.extension()?.to_str()?, "kt" | "kts").then_some(())?;
        // only after `fun`, `val` or `var` is the file read (most searches start on a use)
        let head = t.text.get(..at)?;
        let mut before = head.strip_suffix('`').unwrap_or(head).trim_end();
        while let Some(s) = before.strip_suffix("*/") {
            before = s[..s.rfind("/*")?].trim_end();
        }
        let word = before.rsplit(|c: char| !c.is_alphanumeric()).next()?;
        matches!(word, "fun" | "val" | "var").then_some(())?;
        // a declaration the tab's symbols know is not this rule: no file pass for it
        let rest = t.text.get(at..)?;
        if (t.syms.decls.iter()).any(|d| (d.offset == at || d.offset + 1 == at) && rest.starts_with(d.name.as_str())) {
            return None;
        }
        let f = crate::resolve::FileInfo::new(&t.path, t.text.as_str().into());
        Some((t.path.clone(), vec![f.object_member_decl(at)?]))
    }

    /// What the name at byte `at` of the active file means, when the worker's pass over this
    /// version of the file is done.
    fn resolved_at(&self, at: usize) -> Option<crate::resolve::Res> {
        let t = self.tabs.get(self.active)?;
        if let Some((p, rev, a, res)) = &self.one_res
            && *p == t.path
            && *rev == t.rev
            && *a == at
        {
            return Some(res.clone());
        }
        self.xref.for_file(&t.path, t.rev)?.at(at).cloned()
    }

    /// The one declaration the name at `at` means, when that is known.
    fn ref_target(&self, at: usize) -> Option<crate::resolve::DeclRef> {
        match self.resolved_at(at)? {
            crate::resolve::Res::Decls(v) if v.len() == 1 => v.into_iter().next(),
            _ => None,
        }
    }

    /// What Find References searches for at `at`: the one declaration the name means, or both
    /// accessors of a Java property that one use calls (`x.foo++`: its getter and its setter);
    /// none when that is not known.
    fn ref_targets(&self, at: usize) -> Vec<crate::resolve::DeclRef> {
        use crate::accessors::{Role, java_role};
        match self.resolved_at(at) {
            Some(crate::resolve::Res::Decls(v)) if v.len() == 1 => v,
            // (the getter and the setter may be declared in two files: a class and its parent)
            Some(crate::resolve::Res::Decls(v)) if v.len() == 2 => {
                let index = self.index.read();
                let role = |d: &crate::resolve::DeclRef| {
                    let f = index.files.get(&d.0)?;
                    let x = f.decls.iter().find(|x| x.offset == d.1)?;
                    java_role(&x.name).map(|(r, _)| r == Role::Set)
                };
                if role(&v[0]).zip(role(&v[1])).is_some_and(|(a, b)| a != b) {
                    v
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        }
    }

    /// A declaration as a search hit (name, signature, place).
    fn decl_hit(&self, d: &crate::resolve::DeclRef) -> Option<Hit> {
        let index = self.index.read();
        let f = index.files.get(&d.0)?;
        let x = f.decls.iter().find(|x| x.offset == d.1)?;
        Some(Hit {
            name: x.name.clone(),
            detail: index::describe(f, x),
            path: d.0.clone(),
            offset: d.1,
            score: 0,
        })
    }

    /// Find References of one declaration, on the worker: the places that mean it, plus layouts
    /// and the manifest for a class.
    fn search_usages(
        &mut self,
        word: String,
        targets: Vec<crate::resolve::DeclRef>,
        ctx: &egui::Context,
    ) {
        self.fetches.usages_again = None;
        self.lib_usages_note = None;
        let Some(p) = &self.project else { return };
        let root = p.root.clone();
        let is_type = self
            .index
            .read()
            .files
            .get(&targets[0].0)
            .and_then(|f| f.decls.iter().find(|d| d.offset == targets[0].1))
            .is_some_and(|d| d.kind.is_type());
        let other: Vec<PathBuf> = if is_type {
            p.files.iter().filter(|f| !is_code(f) && !is_prose(f)).cloned().collect()
        } else {
            Vec::new()
        };
        let open: HashMap<PathBuf, std::sync::Arc<str>> = self
            .tabs
            .iter()
            .map(|t| (t.path.clone(), std::sync::Arc::from(t.text.as_str())))
            .collect();
        let (tx, rx) = channel();
        let c = ctx.clone();
        self.status = match self.xref.words.status() {
            Some(why) => format!("Searching for `{word}` ({why})…"),
            None => format!("Searching for `{word}`…"),
        };
        self.xref
            .find_usages_of("find", targets, open, root, move |mut found| {
                // layouts and the manifest name classes
                for f in other {
                    let Ok(text) = std::fs::read_to_string(&f) else { continue };
                    if !text.contains(&word) {
                        continue;
                    }
                    found.extend(
                        text.match_indices(&word)
                            .map(|(o, _)| o)
                            .filter(|&o| word_bounds(&text, o) == (o, o + word.len()))
                            .map(|o| found_line(&f, &text, o)),
                    );
                }
                let _ = tx.send(found);
                c.request_repaint();
            });
        self.find_rx = Some(rx);
        self.open_bottom(Bottom::Find);
    }

    /// Find references of a library member: the calls the worker reads as the same member, kept
    /// when they lead to the same declaration ([`libsrc_ui::exact_usages`]). While the
    /// declaration's source is missing the list is approximate (the status says so); it is made
    /// again when a download ends.
    pub(super) fn search_lib_usages(&mut self, call: crate::resolve::LibCall, ctx: &egui::Context) {
        let Some(p) = &self.project else { return };
        let root = p.root.clone();
        let open: HashMap<PathBuf, std::sync::Arc<str>> = self
            .tabs
            .iter()
            .map(|t| (t.path.clone(), std::sync::Arc::from(t.text.as_str())))
            .collect();
        let Some(base) = self.lookup_base() else { return };
        // the same imports as Go to declaration reads
        let imports = self.active_imports();
        let package = self.active_package();
        let (tx, rx) = channel();
        let (note_tx, note_rx) = channel();
        let c = ctx.clone();
        self.status = format!("Searching for `{}.{}`…", call.class, call.member);
        let target = call.clone();
        // a newer search makes this one stop
        let generation = self.fetches.usages_gen.clone();
        let mine = generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        self.xref.find_lib_usages("find", call.clone(), open, root, move |cands| {
            // the lookups read sources: on their own thread, not the code insight worker
            std::thread::spawn(move || {
                let stale = || generation.load(std::sync::atomic::Ordering::Relaxed) != mine;
                if let Some((found, state)) =
                    libsrc_ui::exact_usages(base, target, imports, package, cands, stale)
                {
                    let _ = note_tx.send(state);
                    let _ = tx.send(found);
                }
                c.request_repaint();
            });
        });
        self.find_rx = Some(rx);
        self.lib_usages_note = Some((call, Instant::now(), note_rx));
        self.open_bottom(Bottom::Find);
    }

    /// Searches every project file (open tabs use their unsaved text) in the background.
    /// `code_refs`: whole identifiers only, outside strings and comments in code files.
    /// What the name at `at` in the active file refers to: its declaration when that is known
    /// for sure, so same-named members of other classes are not counted as its uses.
    fn usage_target(&self, at: usize) -> Option<crate::usage::Target> {
        let t = self.tabs.get(self.active)?;
        let (a, b) = word_bounds(&t.text, at);
        let word = t.text.get(a..b)?;
        if let Some(d) = t
            .syms
            .decls
            .iter()
            .find(|d| d.offset == a && d.name == word)
        {
            return Some(crate::usage::Target::new(
                &self.index.read(),
                &t.path,
                &t.syms,
                d,
                &t.text,
            ));
        }
        // from a use: the one declaration this place can mean
        let index = self.index.read();
        let mut fits = index
            .definitions(word, &t.path)
            .into_iter()
            .take(12)
            .filter_map(|h| {
                let f = index.files.get(&h.path)?;
                let d = f.decls.iter().find(|d| d.offset == h.offset)?;
                let text = self.current_text(&h.path)?;
                Some(crate::usage::Target::new(&index, &h.path, f, d, &text))
            })
            .filter(|target| target.is_use(&t.path, &t.text, &t.syms, a));
        let one = fits.next()?;
        fits.next().is_none().then_some(one)
    }

    fn search_project(
        &mut self,
        word: String,
        code_refs: bool,
        target: Option<crate::usage::Target>,
        only: Option<(PathBuf, Vec<usize>)>,
        ctx: &egui::Context,
    ) {
        let Some(p) = &self.project else { return };
        let files: Vec<PathBuf> = match &only {
            Some((f, _)) => vec![f.clone()],
            None => p.files.iter().filter(|f| !code_refs || !is_prose(f)).cloned().collect(),
        };
        let open: HashMap<PathBuf, String> = self
            .tabs
            .iter()
            .map(|t| (t.path.clone(), t.text.clone()))
            .collect();
        // Find in Files ignores letter case unless "Match case" is on; usages always match it
        let case = code_refs || self.settings.find_case;
        let (tx, rx) = channel();
        let c = ctx.clone();
        self.status = format!("Searching for `{word}`…");
        self.xref.submit("find", move |_, stale| {
            let mut out: Vec<FoundLine> = Vec::new();
            for f in files {
                if stale() {
                    return;
                }
                let Some(text) = open
                    .get(&f)
                    .cloned()
                    .or_else(|| std::fs::read_to_string(&f).ok())
                else {
                    continue;
                };
                if case && !text.contains(&word) {
                    continue;
                }
                let left = 5000 - out.len();
                let hits: Vec<usize> = if let Some((_, offsets)) = &only {
                    offsets.clone()
                } else if !case {
                    crate::edit::find_ignoring_case(&text, &word, left)
                } else if code_refs && is_code(&f) {
                    let hits = crate::refactor::occurrences_in(&f, &text, &word).into_iter();
                    match &target {
                        Some(t) => {
                            let syms = scan(&text);
                            hits.map(|r| r.start)
                                .filter(|&o| t.is_use(&f, &text, &syms, o))
                                .collect()
                        }
                        None => hits.map(|r| r.start).collect(),
                    }
                } else if target.as_ref().is_some_and(|t| !t.is_type) {
                    // a function or property is not named in layouts and manifests
                    Vec::new()
                } else {
                    text.match_indices(&word)
                        .map(|(o, _)| o)
                        .filter(|&o| !code_refs || word_bounds(&text, o) == (o, o + word.len()))
                        .take(left)
                        .collect()
                };
                // the cap holds inside one file too, and lines count on from the last hit (hits go left
                // to right), each line read once, so a file with many matches costs one pass
                let (mut at, mut line, first) = (0, 1, out.len());
                for o in hits.into_iter().take(left) {
                    if stale() {
                        return;
                    }
                    let mut o = o.min(text.len());
                    while !text.is_char_boundary(o) {
                        o -= 1;
                    }
                    let back = o < at;
                    if back {
                        (at, line) = (0, 1);
                    }
                    let nl = text.as_bytes()[at..o].iter().filter(|&&b| b == b'\n').count();
                    line += nl;
                    at = o;
                    let l = match out.last() {
                        // another hit on the line of the last one shows the same line
                        Some(p) if out.len() > first && nl == 0 && !back => {
                            FoundLine { offset: o, ..p.clone() }
                        }
                        _ => found_line_on(&f, &text, o, line),
                    };
                    out.push(l);
                }
                if out.len() >= 5000 {
                    break;
                }
            }
            let _ = tx.send(out);
            c.request_repaint();
        });
        self.find_rx = Some(rx);
        self.open_bottom(Bottom::Find);
    }

    /// Adds kotlin-lsp references the project search missed (each place once, in file order).
    fn merge_found(&mut self, extra: Vec<FoundLine>) {
        let seen: std::collections::HashSet<(PathBuf, usize)> = self
            .found
            .iter()
            .map(|f| (f.path.clone(), f.offset))
            .collect();
        let before = self.found.len();
        self.found.extend(
            extra
                .into_iter()
                .filter(|f| !seen.contains(&(f.path.clone(), f.offset))),
        );
        self.found
            .sort_by(|a, b| a.path.cmp(&b.path).then(a.offset.cmp(&b.offset)));
        self.found_gen += 1;
        self.status = format!(
            "{} references ({} more from kotlin-lsp)",
            self.found.len(),
            self.found.len() - before
        );
    }

    /// Compiles the active file's module, so compile errors show in the editor and Problems.
    fn build_module(&mut self, ctx: &egui::Context) {
        let Some(p) = &self.project else { return };
        let file = self.tabs.get(self.active).map(|t| t.path.clone());
        let module = file
            .as_ref()
            .and_then(|f| p.module_of(f))
            .or_else(|| p.modules.iter().find(|m| m.name != ":"))
            .cloned();
        let Some(m) = module else { return };
        let build = ["build.gradle.kts", "build.gradle"]
            .iter()
            .find_map(|f| std::fs::read_to_string(m.dir.join(f)).ok())
            .unwrap_or_default();
        let prefix = if m.name == ":" {
            String::new()
        } else {
            m.name.clone()
        };
        let task = if build.contains("com.android") || build.contains("android {") {
            "compileDebugKotlin"
        } else {
            "compileKotlin"
        };
        self.run_gradle(format!("{prefix}:{task}"), ctx);
    }

    /// After a Gradle run: compiler errors and warnings become editor marks and Problems rows.
    /// Compiler errors from the console, and Android lint / detekt findings from the reports the
    /// run wrote (`since` is when it started).
    fn collect_build_problems(&mut self, since: Option<SystemTime>) {
        self.build_problems.clear();
        for line in &self.console {
            if let Some((p, l, c, sev, msg)) = compiler_problem(line) {
                self.build_problems
                    .entry(p)
                    .or_default()
                    .push((l, c, sev, msg));
            }
        }
        let mut found = 0;
        if let (Some(p), Some(since)) = (&self.project, since) {
            let dirs: Vec<PathBuf> = p.modules.iter().map(|m| m.dir.clone()).collect();
            for (f, l, c, error, msg) in crate::reports::collect(&dirs, &p.root, since) {
                let sev = if error { 1 } else { 2 };
                self.build_problems
                    .entry(f)
                    .or_default()
                    .push((l, c, sev, msg));
                found += 1;
            }
        }
        if found > 0 {
            self.status = format!(
                "Lint: {}, in Problems",
                translations::count(found, "finding")
            );
            self.bottom = Bottom::Problems;
        }
        let errors: usize = self
            .build_problems
            .values()
            .flatten()
            .filter(|p| p.2 == 1)
            .count();
        if errors > 0 {
            self.status = format!(
                "Build: {errors} compile errors in {} files",
                self.build_problems.len()
            );
            self.bottom = Bottom::Problems;
        }
        for t in self.tabs.iter_mut() {
            t.recolor = true;
        }
    }

    fn run_gradle(&mut self, task: String, ctx: &egui::Context) {
        self.run.pending = None; // a plain task never starts the app afterwards
        self.run_gradle_on(task, None, ctx);
    }

    /// Runs a Gradle task; `serial` makes install tasks target that device. False when it did not
    /// start (the reason is in the Build tab, and in a toast when that tab is not on screen).
    fn run_gradle_on(&mut self, task: String, serial: Option<&str>, ctx: &egui::Context) -> bool {
        if self.refuse_during_checkout() {
            return false;
        }
        let Some(p) = &self.project else { return false };
        if let Some(r) = self.gradle.as_mut() {
            r.stop();
        }
        self.console.clear();
        self.console.push(format!("> ./gradlew {task}"));
        match gradle::Run::start_on(p, &task, serial, ctx.clone()) {
            Ok(r) => {
                self.gradle = Some(r);
                self.gradle_started = Some((task.clone(), Instant::now()));
            }
            Err(e) => {
                self.console.push(format!("Could not start Gradle: {e}"));
                self.gradle = None; // a run stopped above must not end as "Stopped" over this
                self.run.pending = None; // nor start its app: no install will end
                self.status = format!("Could not start Gradle: {e}"); // not "Installing…"
                self.build_done = Some(Some(-1)); // could not start: the Build room says Failed
                self.bottom = Bottom::Build;
                self.toast(format!("Could not start Gradle: {e}"), false, Bottom::Build);
                return false;
            }
        }
        self.bottom = Bottom::Build;
        true
    }

    // ---------- per-frame background work ----------

    fn poll(&mut self, ctx: &egui::Context) {
        self.poll_previews(ctx);
        self.track_nav(ctx);
        self.poll_goto_pending(ctx);
        if let Some(rx) = &self.indexing
            && let Ok((project, index, branch, tree, res)) = rx.try_recv()
        {
            self.indexing = None;
            self.perf.opened_in = self.perf.opening.take().map(|t| t.elapsed());
            self.tree = tree;
            self.res = res;
            self.res_gen += 1;
            self.project_ready(project, index, branch, ctx);
        }
        if let Some(rx) = &self.stability_rx
            && let Ok(s) = rx.try_recv()
        {
            self.stability = s;
            self.outputs_gen += 1;
            self.stability_rx = None;
        }
        if let Some(rx) = &self.find_rx {
            match rx.try_recv() {
                Ok(f) => {
                    self.status = format!("{} matches", f.len());
                    self.found = f;
                    self.found_gen += 1;
                    self.find_rx = None;
                    if let Some(l) = self.lsp_found.take() {
                        self.merge_found(l);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                // the worker's search failed (it logged why): say so instead of searching forever
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.status = "Search failed: internal error".into();
                    self.find_rx = None;
                }
            }
        }
        self.poll_tests();
        self.keep_watch(ctx);
        if let Some(run) = self.gradle.as_mut() {
            let mut done = None;
            for l in run.poll() {
                match l {
                    gradle::Line::Out(s) => self.console.push(s),
                    gradle::Line::Done(code) => done = Some(code),
                }
            }
            if self.console.len() > 20_000 {
                self.console.drain(..self.console.len() - 20_000);
            }
            if let Some(code) = done {
                self.console.push(format!(
                    "Gradle finished: {}",
                    code.map_or("killed".into(), |c| if c == 0 {
                        "OK".into()
                    } else {
                        format!("exit {c}")
                    })
                ));
                self.gradle = None;
                self.build_done = Some(code);
                let since = self
                    .gradle_started
                    .as_ref()
                    .map(|(_, at)| SystemTime::now() - at.elapsed());
                if let Some((task, at)) = self.gradle_started.take() {
                    let secs = at.elapsed().as_secs();
                    let tests = task.contains("UnitTest") || task.contains("AndroidTest");
                    let summary = tests
                        .then(|| crate::android_kit::test_summary(&self.console))
                        .flatten()
                        .filter(|_| code.is_some());
                    let text = match (code, summary) {
                        (_, Some((s, _))) => format!("{s} in {secs} s"),
                        (Some(0), None) => format!("{task} finished in {secs} s"),
                        (Some(c), None) => format!("{task} failed (exit {c}) after {secs} s"),
                        (None, None) => format!("{task} stopped"),
                    };
                    self.toast(text, code == Some(0), Bottom::Build);
                }
                self.after_install(code == Some(0), ctx);
                self.outputs_gen += 1;
                self.manifest_gen += 1;
                self.collect_build_problems(since);
                // a build can write new stability dumps or Compose compiler reports
                if let Some(p) = self.project.take() {
                    self.reload_stability(&p, ctx);
                    self.project = Some(p);
                }
            }
        }
        let events = self.lsp.as_mut().map(|l| l.poll()).unwrap_or_default();
        for e in events {
            match e {
                lsp::Event::Completion { path, at, cursor, items } => {
                    // an answer for an earlier keystroke of the same word would replace a newer list
                    let current = self.tabs.get(self.active).is_some_and(|t| t.cursor == cursor);
                    let word = self.tabs.get(self.active).and_then(|t| t.text.get(at..cursor));
                    let word = word.map(str::to_string);
                    if let Some(c) = self
                        .completion
                        .as_mut()
                        .filter(|c| current && c.start == at && c.path == path)
                    {
                        let mut lsp_items: Vec<Item> = items
                            .into_iter()
                            .map(|(label, detail, insert)| Item {
                                insert: insert.unwrap_or_else(|| label.clone()),
                                label,
                                detail,
                                import: None,
                                template: None,
                            })
                            .collect();
                        // as before: the server's entries, then ours that add an import or a template
                        let rich = |i: &Item| i.import.is_some() || i.template.is_some();
                        lsp_items.extend(c.items.drain(..).filter(|i| rich(i)));
                        // then ours of a name it did not send: it can miss a name the file already
                        // imports, or a library it did not load. Only for the word they were
                        // listed for
                        let same_word = word.as_ref() == Some(&c.typed);
                        let plain = c.own.iter().filter(|i| same_word && !rich(i));
                        for i in plain {
                            if lsp_items.iter().all(|l| l.label != i.label) {
                                lsp_items.push(i.clone());
                            }
                        }
                        c.items = lsp_items;
                        c.items.truncate(80);
                        c.selected = c.selected.min(c.items.len().saturating_sub(1));
                    }
                }
                // an answer asked before the user moved on is dropped
                lsp::Event::Definition(nav, locs) => {
                    if nav == self.nav
                        && let Some((p, line, col)) = locs.into_iter().next()
                        && let Ok(text) = std::fs::read_to_string(&p)
                    {
                        let o = lsp::offset(&text, line, col);
                        if self
                            .tabs
                            .get(self.active)
                            .is_none_or(|t| t.path != p || t.cursor.abs_diff(o) > 0)
                        {
                            self.open_file(&p, Some(o));
                        }
                    }
                }
                lsp::Event::Rename(edits) => self.on_lsp_rename(edits),
                lsp::Event::SyncFailed { limited } => {
                    // the limit can break a sync (a build script that needs another variant's output)
                    if limited {
                        self.lsp_every_variant = true;
                        self.lsp = None; // gone before the next one starts: they share a lock
                        self.lsp_tried = false;
                        self.start_lsp();
                        self.status = "kotlin-lsp's sync of one build variant failed: trying all of them".into();
                        break; // the rest is from the stopped server
                    } else {
                        self.status = "kotlin-lsp could not sync the project: its answers can be missing or old".into();
                    }
                }
                lsp::Event::Exited { code, reason } => {
                    // a notice stays until dismissed; the status line would be written over
                    let name = self.lsp.as_ref().map_or_else(|| "kotlin-lsp".to_string(), |l| l.name.clone());
                    self.notice(lsp_exit_line(&name, code, &reason));
                    self.lsp = None; // not started again: it would end the same way
                    // its errors would stay for ever: nothing is left to take them back
                    self.tabs.iter_mut().for_each(|t| t.set_diagnostics(Vec::new()));
                    break;
                }
                lsp::Event::References(locs) => {
                    let mut texts: HashMap<PathBuf, Option<String>> = HashMap::new();
                    let mut found = Vec::new();
                    for (p, line, col) in locs {
                        // the server's index can lag behind the disk: skip files that are gone
                        let text = texts.entry(p.clone()).or_insert_with(|| {
                            match self.tabs.iter().find(|t| t.path == p && !t.deleted) {
                                Some(t) => Some(t.text.clone()),
                                None => std::fs::read_to_string(&p).ok(),
                            }
                        });
                        if let Some(text) = text {
                            found.push(found_line(&p, text, lsp::offset(text, line, col)));
                        }
                    }
                    if self.lsp_refs_off {
                        // the usages list is this file's own answer (see find_references)
                    } else if self.find_rx.is_some() {
                        self.lsp_found = Some(found);
                    } else {
                        self.merge_found(found);
                    }
                }
                lsp::Event::Diagnostics(path, diags) => {
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.path == path) {
                        let diags = diags
                            .into_iter()
                            .map(|(l, c, s, m)| (lsp::offset(&t.text, l, c), s, m))
                            .collect();
                        t.set_diagnostics(diags);
                        t.recolor = true;
                    }
                }
            }
        }
        // a completion typed while kotlin-lsp was starting or behind asks it once it can
        if let Some(c) = self.completion.as_ref().filter(|c| !c.asked)
            && self.completion_here()
        {
            let start = c.start;
            if self.ask_completion(start)
                && let Some(c) = self.completion.as_mut()
            {
                c.asked = true;
            }
        }
    }

    // ---------- keyboard ----------

    /// The docked diff panel is open and drawn (focus mode and the start screen hide it).
    pub(super) fn panel_on_screen(&self) -> bool {
        self.has_diff() && !self.panels_hidden()
    }

    /// Focus mode, or no project yet: the side panels are not drawn.
    /// Panel `i` (0 bottom, 1 left, 2 right; `id` = its egui id) keeps the stored size. Only the end of a
    /// drag on its own edge handle changes it. Otherwise egui's copy is set back to it, so a size cut by a
    /// small window comes back when the window grows (egui clamps it to the window each frame).
    /// A drag that closes the panel (below its minimum) keeps the size it had; a drag-to-open released
    /// during the opening glide reopens at the stored size (egui ignores that drag's width).
    fn keep_panel_size(&mut self, ctx: &egui::Context, i: usize, id: egui::Id, open: bool, max: f32, rect: Option<egui::Rect>) {
        let handle = id.with("__resize"); // egui's own id for the edge handle (panel.rs `resize_widget_id`)
        let axis = usize::from(i != 0) ^ 1; // bottom: y, sides: x
        let state = egui::PanelState::load(ctx, id);
        if ctx.drag_stopped_id() == Some(handle) {
            if !open {
                return;
            }
            // closed panels have no rect: egui stored the released size when it showed the panel again
            if let Some(size) = rect.or(state.map(|s| s.outer_rect)).map(|r| r.size()[axis])
                && (size - self.settings.panels[i]).abs() >= 0.5
                // cut by a small window and not dragged past the cut (a release during the glide)
                && !(size >= max - 0.5 && self.settings.panels[i] > size)
            {
                self.settings.panels[i] = size;
                self.settings.save();
            }
        } else if ctx.dragged_id() != Some(handle)
            && let Some(mut s) = state
            && (s.outer_rect.size()[axis] - self.settings.panels[i]).abs() >= 0.5
        {
            let mut size = s.outer_rect.size();
            size[axis] = self.settings.panels[i];
            s.outer_rect = egui::Rect::from_min_size(s.outer_rect.min, size);
            ctx.data_mut(|d| d.insert_persisted(id, s));
        }
    }

    fn panels_hidden(&self) -> bool {
        // also while a project opens: only the rail and the opening view (B2-9)
        self.focus || self.project.is_none()
    }

    /// The Next / Previous change shortcuts as text (made once per keymap, not every frame).
    pub(super) fn change_keys(&mut self) -> [String; 2] {
        if self.jump_keys.as_ref().is_none_or(|(k, _)| *k != self.keymap) {
            let t = [
                keymap::text(self.keymap, Action::NextChange),
                keymap::text(self.keymap, Action::PrevChange),
            ];
            self.jump_keys = Some((self.keymap, t));
        }
        self.jump_keys.as_ref().map(|(_, t)| t.clone()).unwrap_or_default()
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        for (action, chord) in keymap::bindings(self.keymap) {
            if ctx.input_mut(|i| i.consume_shortcut(&chord)) {
                self.run(action, ctx);
            }
        }
        // Cmd+Shift+[ / ] may arrive as { / } (the shifted key): the same jumps
        for (fwd, k) in [(true, egui::Key::CloseCurlyBracket), (false, egui::Key::OpenCurlyBracket)] {
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, k)) {
                self.jump_change(fwd);
            }
        }
        // double Shift: two Shift presses within 400 ms with no other key between
        let (shift, other_key) = ctx.input(|i| {
            (
                i.modifiers.shift && !i.modifiers.command && !i.modifiers.alt,
                i.events
                    .iter()
                    .any(|e| matches!(e, egui::Event::Key { .. } | egui::Event::Text(_))),
            )
        });
        if other_key {
            self.last_shift = None;
        }
        if shift && !self.shift_down {
            if self
                .last_shift
                .is_some_and(|t| t.elapsed().as_millis() < 400)
            {
                self.open_search(SearchKind::Everywhere);
                self.last_shift = None;
            } else {
                self.last_shift = Some(Instant::now());
            }
        }
        self.shift_down = shift;
    }

    /// Analyses edited tabs once typing pauses (or now, when `force`): symbols, Compose checks,
    /// the project index and kotlin-lsp. Commands that read them force it first.
    fn settle(&mut self, force: bool) {
        for t in self.tabs.iter_mut() {
            let Some(at) = t.dirty_since else { continue };
            if !force && at.elapsed() < SETTLE {
                if let Some(ctx) = &self.ctx {
                    ctx.request_repaint_after(SETTLE - at.elapsed());
                }
                continue;
            }
            t.reanalyse();
            self.index.put(t.path.clone(), t.syms.clone());
            if let Some(l) = self.lsp.as_mut() {
                l.did_change(&t.path, &t.text);
            }
        }
    }

    /// The path of the open file and the declaration around the cursor, like Android Studio's
    /// navigation bar: `app › src › … › UserCard.kt › UserCard`. Click a declaration to jump to it.
    fn breadcrumb(&mut self, ui: &mut Ui) -> egui::Id {
        // while the docked diff panel is on screen the keys move through it, not this tab
        let jump_keys = if self.panel_on_screen() {
            [String::new(), String::new()]
        } else {
            self.change_keys()
        };
        let Some(t) = self.tabs.get(self.active) else {
            return ui.next_auto_id();
        };
        let root = self
            .project
            .as_ref()
            .map(|p| p.root.clone())
            .unwrap_or_default();
        let rel = t.path.strip_prefix(&root).unwrap_or(&t.path);
        let parts: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        // long paths keep the module, "…", and the last two folders
        let shown: Vec<String> = if parts.len() > 5 {
            [
                parts[..1].to_vec(),
                vec!["…".into()],
                parts[parts.len() - 3..].to_vec(),
            ]
            .concat()
        } else {
            parts
        };
        let mut text = shown.join(" › ");
        let inside: Vec<&crate::kotlin::Decl> = t
            .syms
            .decls
            .iter()
            .filter(|d| d.body.as_ref().is_some_and(|b| b.contains(&t.cursor)))
            .collect();
        let mut jump = None;
        let mut diff_ctl = None;
        let blocked = self.diff_blocked();
        let shortcut = keymap::text(self.keymap, Action::ToggleDiff);
        let r = ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for d in inside.iter().filter_map(|d| d.container.as_ref()).take(1) {
                text.push_str(&format!(" › {d}"));
            }
            let label = ui.label(RichText::new(&text).small().color(theme::t().weak));
            for d in &inside {
                if ui
                    .link(RichText::new(format!("› {}", d.name)).small())
                    .clicked()
                {
                    jump = Some(d.offset);
                }
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                diff_ctl = diff_view::controls(
                    ui,
                    &t.diff,
                    blocked,
                    &shortcut,
                    [&jump_keys[0], &jump_keys[1]],
                );
            });
            label.id
        });
        if let Some(o) = jump {
            let p = t.path.clone();
            self.open_file(&p, Some(o));
        }
        if let Some(c) = diff_ctl {
            self.diff_ctl(c);
        }
        r.inner
    }

    /// Puts one uncommitted change back to its HEAD lines (the click on a change bar).
    fn revert_hunk(&mut self, h: &crate::git::Hunk) {
        if self.refuse_during_checkout() || self.active_editor_readonly() {
            return;
        }
        self.nav += 1; // the user's edit
        let Some(t) = self.tabs.get_mut(self.active) else {
            return;
        };
        let line_start =
            |n: usize| -> usize { t.text.split_inclusive('\n').take(n).map(str::len).sum() };
        let (a, b) = (line_start(h.new_start), line_start(h.new_start + h.new_len));
        let mut old: String = h.old.iter().map(|l| format!("{l}\n")).collect();
        if b == t.text.len() && !t.text.ends_with('\n') && old.ends_with('\n') {
            old.pop(); // the file's last line had no newline
        }
        t.text.replace_range(a..b, &old);
        t.caret = Some(a);
        t.mark_edited();
        self.status = format!("Reverted {} line(s) to HEAD", h.old.len().max(h.new_len));
    }

    /// Runs one command, from a shortcut or a menu.
    fn run(&mut self, action: Action, ctx: &egui::Context) {
        if self.merged_manifest_selected()
            && matches!(action, Action::Complete | Action::Find | Action::Replace | Action::FindNext
                | Action::FindPrev)
        {
            return;
        }
        if self.active_editor_readonly()
            && matches!(action, Action::Rename | Action::ExtractVariable | Action::OptimizeImports | Action::QuickFix)
        {
            return;
        }
        // commands that change files or start a build wait for a running checkout
        let edits = matches!(
            action,
            Action::Complete
                | Action::Rename
                | Action::ExtractVariable
                | Action::OptimizeImports
                | Action::ToggleComment
                | Action::DeleteLine
                | Action::DuplicateLine
                | Action::MoveLineUp
                | Action::MoveLineDown
                | Action::QuickFix
                | Action::NewFile
        );
        if edits && self.refuse_during_checkout() {
            return;
        }
        self.settle(true);
        // a command is the user moving on (saving or building leaves them where they are)
        if !matches!(action, Action::Save | Action::Build) {
            self.nav += 1;
        }
        let open = |kind| Some(Search::new(kind));
        match action {
            Action::GotoClass => self.open_search(SearchKind::Class),
            Action::GotoFile => self.open_search(SearchKind::File),
            Action::GotoSymbol => self.open_search(SearchKind::Symbol),
            Action::Everywhere => self.open_search(SearchKind::Everywhere),
            Action::Recent => self.search = open(SearchKind::Recent),
            Action::Structure => self.search = open(SearchKind::Structure),
            Action::GotoLine => self.search = open(SearchKind::GotoLine),
            Action::FindInFiles => self.search = open(SearchKind::FindInFiles),
            Action::GotoDefinition => self.goto_definition(),
            Action::References => self.find_references(ctx),
            Action::Implementations => self.goto_implementations(),
            Action::Find | Action::Replace => self.open_find(),
            Action::FindNext | Action::FindPrev if self.find.is_none() => self.open_find(),
            Action::FindNext => self.find_step(true),
            Action::FindPrev => self.find_step(false),
            Action::Build if self.merged_manifest_selected() => self.build_manifest(ctx),
            Action::Build => self.build_module(ctx),
            Action::Settings => self.show_settings = true,
            Action::LocalHistory => {
                self.history_for = self.tabs.get(self.active).map(|t| t.path.clone())
            }
            Action::LocateFile => self.locate_file(),
            Action::Back => self.back(),
            Action::Forward => self.fwd(),
            Action::Complete => {
                if !self.tabs.is_empty() {
                    self.update_completion(true);
                }
            }
            Action::Rename => self.start_rename(),
            Action::ExtractVariable => self.start_extract(),
            Action::OptimizeImports => self.optimize_imports(),
            Action::ToggleComment => self.line_edit(|t, s| Some(edit::toggle_comment(t, s))),
            Action::DeleteLine => self.line_edit(|t, s| Some(edit::delete_lines(t, s))),
            Action::DuplicateLine => self.line_edit(|t, s| Some(edit::duplicate_lines(t, s))),
            Action::MoveLineUp => self.line_edit(|t, s| edit::move_lines(t, s, true)),
            Action::MoveLineDown => self.line_edit(|t, s| edit::move_lines(t, s, false)),
            Action::Save if self.merged_manifest_selected() => self.save_manifest_inputs(),
            Action::Save => self.save(),
            Action::CloseTab => self.close_tab(self.active),
            Action::Shortcuts => self.show_shortcuts = !self.show_shortcuts,
            Action::NewWindow => self.new_window(),
            Action::Palette => self.search = open(SearchKind::Actions),
            Action::ToggleProject => self.toggle_files(),
            Action::ToggleRight => self.toggle_preview(),
            Action::ToggleBottom => self.toggle_panel(|a| &mut a.show_bottom),
            Action::FocusMode => self.focus = !self.focus,
            Action::RunApp => {
                if self.gradle.is_none() && self.run.launching.is_none() {
                    self.run_on_device(crate::device::Launch::App, ctx);
                }
            }
            Action::RunTask => {
                let t = self.gradle_task.clone();
                self.run_gradle(t, ctx);
            }
            Action::QuickFix => self.quick_fix(),
            Action::Translations => self.translations.open = true,
            Action::DeepLink => {
                self.deep_link = Some(self.res.links.first().cloned().unwrap_or_default())
            }
            Action::NewFile => self.new_file(None),
            Action::ToggleDiff => self.toggle_diff(),
            Action::NextChange => self.jump_change(true),
            Action::PrevChange => self.jump_change(false),
        }
    }

    /// Opens or closes one panel. In focus mode it leaves focus mode with only that panel open.
    fn toggle_panel(&mut self, panel: fn(&mut App) -> &mut bool) {
        if self.focus {
            self.focus = false;
            self.show_project = false;
            self.show_right = false;
            self.show_bottom = false;
            *panel(self) = true;
        } else {
            let open = panel(self);
            *open = !*open;
        }
    }

    /// Files (⌘1): the drawer with the tree. On the pull request list it shows the tree instead.
    fn toggle_files(&mut self) {
        if self.show_project && !self.focus && !self.prs.shown {
            self.show_project = false;
            return;
        }
        if self.focus {
            self.toggle_panel(|a| &mut a.show_project); // leaves focus mode with only the drawer
        }
        self.show_project = true;
        self.prs.shown = false;
        self.drawer_before_review = None;
    }

    /// Preview (⌘9): the right pane on its Compose tab. On Current changes it switches the tab.
    fn toggle_preview(&mut self) {
        if self.show_right && !self.focus && self.right != Right::Compose {
            self.right = Right::Compose;
        } else {
            self.toggle_panel(|a| &mut a.show_right);
            self.right = Right::Compose;
        }
    }

    /// Esc nothing else used this frame closes the newest pane (the drawer only on the tree: the
    /// pull request list is the Review room); the editor gets the focus back, its text stays.
    /// `busy`: a window, popup or waiting jump that takes Esc was there when the frame began.
    fn esc_closes_pane(&mut self, ctx: &egui::Context, busy: bool) {
        let seen = (self.show_project, self.show_right);
        if seen.1 && !self.panes_seen.1 {
            self.right_newest = true;
        } else if seen.0 && !self.panes_seen.0 {
            self.right_newest = false;
        }
        let drawer = self.show_project && !self.prs.shown;
        if !busy
            && !self.panels_hidden()
            && (drawer || self.show_right)
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            if self.show_right && (self.right_newest || !drawer) {
                self.show_right = false;
            } else {
                self.show_project = false;
            }
            if let Some(t) = self.tabs.get(self.active) {
                let id = egui::Id::unique(("editor", &t.path));
                ctx.memory_mut(|m| m.request_focus(id));
            }
        }
        self.panes_seen = (self.show_project, self.show_right);
        // Review's saved drawer is only good while the drawer shows the pull requests: closed by
        // a drag, focus mode or another panel's key, Code must not open it again
        if !(self.show_project && self.prs.shown) {
            self.drawer_before_review = None;
        }
        let editor = self.tabs.get(self.active).map(|t| egui::Id::unique(("editor", &t.path)));
        self.field_focus = ctx
            .memory(|m| m.focused())
            .is_some_and(|f| Some(f) != editor && Some(f) != self.editor_seen);
        self.editor_seen = editor;
    }

    /// Something on screen that answers Esc itself (or must keep it): then Esc closes no pane.
    fn esc_busy(&self, ctx: &egui::Context) -> bool {
        let (search, open) = self.dialogs();
        // a text field other than the editor (the Files filter, a commit message) leaves its
        // focus on Esc without taking the key; egui drops the focus before this frame runs, so
        // the last frame's end tells
        self.field_focus
            || self.close_asked
            || self.switch_to.is_some()
            || self.capture.last.is_some()
            || search.is_some()
            || open.contains(&true)
            || self.goto_pending.is_some()
            || self.fix_popup.is_some()
            || self.completion.is_some()
            || self.translations.open
            || self.deep_link.is_some()
            || self.new_file_window.is_some()
            || egui::Popup::is_any_open(ctx)
    }

    fn active_editor_readonly(&self) -> bool {
        self.merged_manifest_selected() || self.tabs.get(self.active).is_some_and(|tab| tab.readonly)
    }

    /// Applies a line command to the active tab's selection (or cursor line).
    fn line_edit(&mut self, f: impl Fn(&str, std::ops::Range<usize>) -> Option<(String, usize)>) {
        if self.active_editor_readonly() {
            return;
        }
        let Some(t) = self.tabs.get_mut(self.active) else {
            return;
        };
        let sel = if t.selection.is_empty() {
            t.cursor..t.cursor
        } else {
            t.selection.clone()
        };
        let Some((text, cursor)) = f(&t.text, sel) else {
            return;
        };
        t.text = text;
        t.caret = Some(cursor.min(t.text.len()));
        t.reanalyse();
        let (path, text) = (t.path.clone(), t.text.clone());
        self.index.put(path.clone(), t.syms.clone());
        if let Some(l) = self.lsp.as_mut() {
            l.did_change(&path, &text);
        }
    }

    pub(super) fn set_keymap(&mut self, km: Keymap) {
        self.keymap = km;
        save_setting("keymap", km.name());
        self.status = format!("Keymap: {}", km.name());
    }

    /// Asks for a project and opens it in a new window: another Droid Lite process, so each
    /// window has its own project, tabs and Gradle runs.
    fn new_window(&mut self) {
        let Some(dir) = rfd::FileDialog::new()
            .set_title("Open a project in a new window")
            .pick_folder()
        else {
            return;
        };
        let started = window_command(&dir).and_then(|mut c| c.spawn());
        self.status = match started {
            Ok(mut child) => {
                // reap it when that window closes
                std::thread::spawn(move || child.wait());
                format!("Opened {} in a new window", dir.display())
            }
            Err(e) => format!("Could not open a new window: {e}"),
        };
    }

    fn help_menu(&mut self, ui: &mut Ui) {
        ui.menu_button("Help", |ui| {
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
            if ui
                .add(
                    egui::Button::new("Settings…")
                        .shortcut_text(keymap::text(self.keymap, Action::Settings)),
                )
                .clicked()
            {
                self.show_settings = true;
                ui.close();
            }
            if ui
                .button(format!(
                    "{}  Keyboard shortcuts   {}",
                    ic::KEYBOARD,
                    keymap::text(self.keymap, Action::Shortcuts)
                ))
                .clicked()
            {
                self.show_shortcuts = true;
                ui.close();
            }
            ui.separator();
            ui.label(
                RichText::new("Keymap")
                    .color(crate::theme::t().weak)
                    .small(),
            );
            for km in [Keymap::Eclipse, Keymap::AndroidStudio] {
                if ui.radio(self.keymap == km, km.name()).clicked() {
                    self.set_keymap(km);
                    ui.close();
                }
            }
        });
    }

    fn shortcuts_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_shortcuts;
        egui::Window::new(format!("Keyboard shortcuts · {}", self.keymap.name()))
            .open(&mut open)
            .collapsible(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                egui::Grid::new("shortcuts")
                    .striped(true)
                    .num_columns(2)
                    .spacing([24.0, 6.0])
                    .show(ui, |ui| {
                        let mut seen = Vec::new();
                        for (action, _) in keymap::bindings(self.keymap) {
                            if seen.contains(&action) {
                                continue;
                            }
                            seen.push(action);
                            ui.label(action.label());
                            ui.label(
                                RichText::new(keymap::text(self.keymap, action))
                                    .monospace()
                                    .color(crate::theme::t().weak),
                            );
                            ui.end_row();
                        }
                        ui.label("Go to declaration");
                        ui.label(
                            RichText::new("⌘-click")
                                .monospace()
                                .color(crate::theme::t().weak),
                        );
                        ui.end_row();
                    });
            });
        self.show_shortcuts = open;
    }

    // ---------- search popup ----------

    fn refresh(&self, s: &mut Search) {
        s.hits = if s.kind == SearchKind::Pick {
            index::rank_by(&s.query, s.pinned.iter(), |h| &h.name, 200)
                .into_iter()
                .map(|(score, h)| Hit { score, ..h.clone() })
                .collect()
        } else {
            let name = index::goto_name(&s.query, None);
            let key = self.other_key(s.kind, &name);
            // a kept ranking or a running one of another key is stale
            let other = s.other.take().filter(|(k, _)| Some(k) == key.as_ref());
            if s.other_rx.as_ref().is_some_and(|(k, _)| Some(k) != key.as_ref()) {
                s.other_rx = None;
            }
            let part = match (&other, &key, self.project.as_ref()) {
                (Some((k, hits)), ..) => OtherPart::Ready(&k.name, hits),
                _ if s.other_rx.is_some() => OtherPart::Wait,
                (None, Some(key), Some(p)) => {
                    // one scan of the letter masks a keystroke: more than OTHER_SYNC go to a worker
                    let rows: Vec<&PathBuf> = survivors(&p.other, &p.other_letters, &name).take(OTHER_SYNC + 1).collect();
                    match rows.len() > OTHER_SYNC {
                        true => {
                            self.rank_other_on_worker(s, key.clone());
                            OtherPart::Wait
                        }
                        false => OtherPart::Rows(&name, rows),
                    }
                }
                _ => OtherPart::Now,
            };
            let hits = self.goto_hits_with(s.kind, &s.query, &mut s.wide, &part);
            s.other = other;
            hits
        };
        s.selected = 0;
        s.keep = None;
        s.stale = false;
    }

    /// [`App::refresh`] that keeps a row the user moved to selected while it is listed; one the
    /// interim list of a running ranking lacks comes back when the answer has it.
    fn refresh_keep(&self, s: &mut Search) {
        let picked = match s.selected {
            0 => s.keep.take(),
            i => s.hits.get(i).map(|h| (h.path.clone(), h.offset)),
        };
        self.refresh(s);
        match picked.as_ref().and_then(|p| s.hits.iter().position(|h| (&h.path, h.offset) == (&p.0, p.1))) {
            Some(i) => s.selected = i,
            None => s.keep = picked.filter(|_| s.other_rx.is_some()),
        }
    }

    /// The key of a ranking of the files of other kinds for `name`; None when the window lists no
    /// files or no project is open.
    fn other_key(&self, kind: SearchKind, name: &str) -> Option<OtherKey> {
        let p = self.project.as_ref()?;
        matches!(kind, SearchKind::File | SearchKind::Everywhere).then(|| OtherKey {
            name: name.to_string(),
            list: p.other_gen,
            tabs: self.tabs.iter().map(|t| t.path.clone()).collect(),
            active: self.tabs.get(self.active).map(|t| t.path.clone()),
            nav: self.nav,
        })
    }

    /// Ranks Go to File's files of other kinds for `key` on a worker (100 000 assets took ~70 ms
    /// a keystroke here); [`App::poll_other`] takes the answer.
    fn rank_other_on_worker(&self, s: &mut Search, key: OtherKey) {
        let Some(p) = self.project.as_ref() else {
            return;
        };
        let (other, letters) = (p.other.clone(), p.other_letters.clone());
        let (project, root) = (p.without_files(), p.root.clone());
        let (here, open) = (key.active.clone(), key.tabs.clone());
        let (tx, rx) = channel();
        let (ctx, q) = (self.ctx.clone(), key.name.clone());
        std::thread::spawn(move || {
            #[cfg(test)]
            hold::wait(&hold::OTHER);
            let near = near_from(here.as_deref(), open, Some(&project));
            let _ = tx.send(rank_files(&q, &mut survivors(&other, &letters, &q), OTHER_LIMIT, false, &root, &near));
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
        s.other_rx = Some((key, rx));
    }

    /// Each frame: the worker's answer joins the list when its key is still the window's; a
    /// stale answer, or a kept ranking whose list, tabs or `nav` changed, ranks again.
    fn poll_other(&self, s: &mut Search) {
        if s.other_rx.is_none() && s.other.is_none() {
            return;
        }
        let key = self.other_key(s.kind, &index::goto_name(&s.query, None));
        if let Some((k, rx)) = &s.other_rx
            && let Ok(hits) = rx.try_recv()
        {
            let k = k.clone();
            s.other_rx = None;
            s.other = (Some(&k) == key.as_ref()).then_some((k, hits));
            self.refresh_keep(s);
            return;
        }
        let stale = |k: &OtherKey| Some(k) != key.as_ref();
        if s.other_rx.as_ref().is_some_and(|(k, _)| stale(k)) || s.other.as_ref().is_some_and(|(k, _)| stale(k)) {
            self.refresh_keep(s);
        }
    }

    fn search_window(&mut self, ctx: &egui::Context) {
        let Some(mut s) = self.search.take() else {
            return;
        };
        let mut chosen: Option<(PathBuf, usize, String)> = None;
        let mut close = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        let down = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown));
        let up = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp));
        let enter = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
        if down {
            s.selected = (s.selected + 1).min(s.hits.len().saturating_sub(1));
        }
        if up {
            s.selected = s.selected.saturating_sub(1);
        }
        // a second press waits for this frame's edits, after the text field
        if s.stale && !s.wide.toggle {
            self.refresh(&mut s);
        }
        if up || down {
            s.keep = None;
        }
        // Enter opens the row highlighted now, also while files of other kinds are still ranked;
        // an answer is taken only after it (below), so it never changes what Enter opens
        if enter {
            if s.kind == SearchKind::GotoLine {
                if let Some(t) = self.tabs.get(self.active)
                    && let Some(o) = edit::line_offset(&t.text, &s.query)
                {
                    chosen = Some((t.path.clone(), o, String::new()));
                }
                close = true;
            } else if s.kind == SearchKind::FindInFiles {
                if !s.query.is_empty() {
                    self.found_title = format!("Text `{}`", s.query);
                    self.search_project(s.query.clone(), false, None, None, ctx);
                }
                close = true;
            } else if let Some(h) = s.hits.get(s.selected) {
                chosen = Some((h.path.clone(), h.offset, h.name.clone()));
            }
        }
        self.poll_other(&mut s);
        let title = s.title.clone().unwrap_or_else(|| {
            format!(
                "{}   {}",
                s.kind.action().label(),
                keymap::text(self.keymap, s.kind.action())
            )
        });
        let hint = s.kind.hint();
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_TOP, [0.0, 60.0])
            .default_width(640.0)
            .show(ctx, |ui| {
                let r = ui.add(
                    TextEdit::singleline(&mut s.query)
                        .desired_width(f32::INFINITY)
                        .hint_text(hint),
                );
                r.request_focus();
                // Android Studio's sign of the state; a click is a choice by hand, as the shortcut
                // again
                if s.kind == SearchKind::FindInFiles
                    && ui
                        .checkbox(&mut self.settings.find_case, "Match case")
                        .clicked()
                {
                    self.settings.save();
                }
                if Wide::tab(s.kind).is_some() {
                    let mut on = s.wide.on;
                    if ui.checkbox(&mut on, "Include non-project items").clicked() {
                        // searched now, so the rows below show the state the box shows
                        s.wide.toggle = !s.wide.toggle;
                        self.refresh(&mut s);
                    }
                }
                egui::ScrollArea::vertical()
                    .max_height(420.0)
                    .show(ui, |ui| {
                        for (i, h) in s.hits.iter().enumerate() {
                            let sel = i == s.selected;
                            let resp = ui.horizontal(|ui| {
                                let r = ui.selectable_label(
                                    sel,
                                    RichText::new(&h.name).strong().monospace(),
                                );
                                ui.label(RichText::new(&h.detail).weak().small());
                                r
                            });
                            if sel && (up || down) {
                                resp.inner.scroll_to_me(Some(Align::Center));
                            }
                            if resp.inner.clicked() {
                                chosen = Some((h.path.clone(), h.offset, h.name.clone()));
                            }
                        }
                    });
                // after the rows, so a click acts on the list it was made on
                if r.changed() || s.wide.toggle {
                    self.refresh(&mut s);
                }
            });
        if let Some((p, o, name)) = chosen {
            if s.kind == SearchKind::Actions {
                if let Some(a) = keymap::ALL.get(o) {
                    self.run(*a, ctx);
                }
            } else {
                // `Main.kt:12`: the hit opens at that line, as in Android Studio
                let line = matches!(
                    s.kind,
                    SearchKind::Class | SearchKind::Symbol | SearchKind::File | SearchKind::Everywhere
                )
                .then(|| index::goto_line(&s.query))
                .flatten();
                // a new navigation by the user: a jump still waiting (kotlin-lsp) is dropped now,
                // not when the read lands
                self.nav += 1;
                if !self.open_lib_later(&p, o, &name, line) {
                    self.open_file(&p, Some(o));
                    self.after_open(&p, o, &name, line);
                }
            }
            return;
        }
        if !close {
            self.search = Some(s);
        }
    }

    /// Opens a Go to window; the same one again includes or leaves out the library items, as
    /// Android Studio's second press of the shortcut.
    fn open_search(&mut self, kind: SearchKind) {
        if let Some(s) = self.search.as_mut().filter(|s| s.kind == kind && s.pinned.is_empty()) {
            s.wide.toggle = !s.wide.toggle;
            return;
        }
        // as Android Studio's tabs of one window: each keeps its state once a choice was made by
        // hand; before that a new tab starts off; Search Everywhere's state holds for every tab
        let prev = self.search.as_ref().filter(|s| Wide::tab(s.kind).is_some());
        let wide = match (prev, Wide::tab(kind)) {
            (Some(s), Some(j)) => {
                let w = &s.wide;
                let mut wide = Wide {
                    on: w.tabs[j],
                    by_hand: w.by_hand,
                    tabs: w.tabs,
                    ..Wide::default()
                };
                wide.set(kind, w.by_hand && w.tabs[j]);
                wide
            }
            _ => Wide::default(),
        };
        self.search = Some(Search {
            wide,
            ..Search::new(kind)
        });
    }

    /// The tests' and the measures' Go to: the files of other kinds always ranked here.
    #[cfg(test)]
    fn goto_hits(&self, kind: SearchKind, q: &str, wide: &mut Wide) -> Vec<Hit> {
        self.goto_hits_with(kind, q, wide, &OtherPart::Now)
    }

    /// The hits of a Go to window with its "include non-project items" state, as Android Studio's
    /// `SearchEverywhereUI`: on by itself when the project has no hit for the query, off again once
    /// the query no longer holds the text that found nothing. The files of other kinds come as
    /// `other` says.
    fn goto_hits_with(&self, kind: SearchKind, q: &str, wide: &mut Wide, other: &OtherPart) -> Vec<Hit> {
        let libs = matches!(kind, SearchKind::Class | SearchKind::Symbol | SearchKind::Everywhere);
        if libs {
            wide.text(kind, q);
        }
        wide.press(kind);
        // Search Everywhere asks each part with that part's own choice (Symbol lists classes too)
        let chose = |k| Wide::tab(k).is_some_and(|i| wide.tabs[i]);
        let every = kind == SearchKind::Everywhere;
        let lib = if wide.on || every && chose(SearchKind::Symbol) {
            Some(false)
        } else {
            (every && chose(SearchKind::Class)).then_some(true)
        };
        // Recent files stay above the results and do not prevent an automatic library search.
        let mut top = Vec::new();
        let mut hits = self.search_hits(kind, q, lib, &mut top, other);
        if !libs {
            return hits;
        }
        // a `/command ` at the start is not part of the pattern (Java's `^/\S+\s*`)
        let space = |c: char| matches!(c, ' ' | '\t' | '\n' | '\x0B' | '\x0C' | '\r');
        let pattern = match q.strip_prefix('/') {
            Some(r) if r.starts_with(|c| !space(c)) => {
                r.trim_start_matches(|c| !space(c)).trim_start_matches(space)
            }
            _ => q,
        };
        // (not while the files of other kinds are still ranked: they may be the hits)
        let waiting = matches!(other, OtherPart::Wait);
        if hits.is_empty() && !wide.on && !wide.by_hand && !pattern.is_empty() && !waiting {
            wide.set(kind, true);
            wide.not_found = Some(pattern.to_string());
            // the project part is empty: the wide list is the library part alone
            hits = self.lib_part(kind, q, false);
            hits.sort_by_key(|h| std::cmp::Reverse(h.score));
        }
        if top.is_empty() {
            return hits;
        }
        top.extend(hits);
        top
    }

    /// [`index::near`] with the active tab as Android Studio's context (the file in the editor).
    fn near(&self) -> impl Fn(&Path) -> index::Near + '_ {
        let here = self.tabs.get(self.active).map(|t| t.path.as_path());
        near_from(here, self.tabs.iter().map(|t| t.path.clone()).collect(), self.project.as_ref())
    }

    /// The library items of a Go to window, for its "include non-project items"; `types`: in
    /// Search Everywhere, only the classes.
    fn lib_part(&self, kind: SearchKind, q: &str, types: bool) -> Vec<Hit> {
        match kind {
            SearchKind::Class => self.lib_hits(&index::goto_name(q, Some(true)), true, true, 30),
            SearchKind::Symbol => self.lib_hits(&index::goto_name(q, Some(false)), false, true, 30),
            SearchKind::Everywhere => {
                self.lib_hits(&index::goto_name(q, Some(false)), types, false, 10)
            }
            _ => Vec::new(),
        }
    }

    /// `lib`: with the library items (Android Studio's "include non-project items"), in Search
    /// Everywhere only the classes when `Some(true)`.
    fn search_hits(&self, kind: SearchKind, q: &str, lib: Option<bool>, top: &mut Vec<Hit>, other: &OtherPart) -> Vec<Hit> {
        let root = self
            .project
            .as_ref()
            .map(|p| p.root.clone())
            .unwrap_or_default();
        let near = self.near();
        // the project part and the library part in one list, each in its own order (`rank`'s): of
        // an equal score by name, the nearer first (a project item and a library one by their
        // module); else the project's first
        let merge = |q: &str, qualified: bool, project: Vec<Hit>, lib: Vec<Hit>| {
            let other = |h: &Hit| index::other_case(q, qualified, &h.name);
            let first = |a: &Hit, b: &Hit| {
                (b.score.cmp(&a.score))
                    .then_with(|| other(a).cmp(&other(b)))
                    .then_with(|| index::ignore_case(&a.name, &b.name))
                    .then_with(|| a.name.cmp(&b.name))
                    .then_with(|| {
                        let n = |h: &Hit| libs_ui::hit_near(&h.path, &near);
                        n(b).cmp(&n(a))
                    })
                    .is_lt()
            };
            // both parts are already in this order: one merge pass by `first`
            let (mut i, mut j) = (0, 0);
            let mut v = Vec::with_capacity(project.len() + lib.len());
            while i < project.len() && j < lib.len() {
                let (a, b) = (&project[i], &lib[j]);
                if first(b, a) {
                    v.push(b.clone());
                    j += 1;
                } else {
                    v.push(a.clone());
                    i += 1;
                }
            }
            v.extend(project[i..].iter().chain(&lib[j..]).cloned());
            v
        };
        let files = |q: &str, paths: &mut dyn Iterator<Item = &PathBuf>, limit, recent| {
            rank_files(q, paths, limit, recent, &root, &near)
        };
        // the project's files: the indexed ones first of an equal score, then the other kinds
        // (names only), so a code query's first items are as they were
        let listed = |q: &str, limit| -> Vec<Hit> {
            let mut a = files(q, &mut self.project.iter().flat_map(|p| p.files.iter()), limit, false).into_iter().peekable();
            let b = match other {
                OtherPart::Ready(for_q, hits) if *for_q == q => hits.to_vec(),
                OtherPart::Rows(for_q, rows) if *for_q == q => files(q, &mut rows.iter().copied(), limit, false),
                OtherPart::Wait => Vec::new(),
                _ => files(q, &mut self.project.iter().flat_map(|p| survivors(&p.other, &p.other_letters, q)), limit, false),
            };
            let mut b = b.into_iter().peekable();
            let mut v = Vec::new();
            while v.len() < limit {
                let next = match (a.peek(), b.peek()) {
                    (Some(x), Some(y)) if y.score > x.score => b.next(),
                    (Some(_), _) => a.next(),
                    (None, _) => b.next(),
                };
                let Some(h) = next else { break };
                v.push(h);
            }
            v
        };
        match kind {
            SearchKind::Class => {
                let name = &index::goto_name(q, Some(true));
                let v = self.index.read().find(name, true, 60, true, &near);
                let lib = lib.map(|types| self.lib_part(kind, q, types));
                let mut v = merge(name, true, v, lib.unwrap_or_default());
                v.truncate(60);
                v
            }
            SearchKind::Symbol => {
                let name = &index::goto_name(q, Some(false));
                let v = self.index.read().find(name, false, 60, true, &near);
                let lib = lib.map(|types| self.lib_part(kind, q, types));
                let mut v = merge(name, true, v, lib.unwrap_or_default());
                v.truncate(60);
                v
            }
            SearchKind::File => listed(&index::goto_name(q, None), 60),
            SearchKind::Recent => files(q, &mut self.recent.iter(), 60, true),
            SearchKind::Everywhere => {
                // each part reads the query as its own Go to does
                let sym = &index::goto_name(q, Some(false));
                let v = self.index.read().find(sym, false, 30, false, &near);
                let lib = lib.map(|types| self.lib_part(kind, q, types));
                let mut v = merge(sym, false, v, lib.unwrap_or_default());
                // Android Studio's recent files on top (`RecentFilesSEContributor`, on by
                // `search.everywhere.recent.at.top`): the history newest first without the file in
                // the editor, by score, then that order; matched on the name only, so a `/` finds none
                let name = &index::goto_name(q, None);
                let editor = self.tabs.get(self.active).map(|t| &t.path);
                let mut checked = Vec::new();
                if !q.contains('/') {
                    let recent = &mut self.recent.iter().filter(|p| Some(*p) != editor);
                    // a file gone from the disk is not listed (IntelliJ's `isValid`), a library
                    // file while its archive is there; only the matches are checked
                    let live = |h: &Hit| {
                        checked.push(h.path.clone());
                        libs_ui::lib_archive(&h.path).as_deref().unwrap_or(&h.path).is_file()
                    };
                    top.extend(files(name, recent, MAX_RECENT, true).into_iter().filter(live).take(15));
                }
                // Neither a file on top nor a stale project entry counts in the Files part's 15.
                let mut f = listed(name, 15 + checked.len());
                f.retain(|h| !checked.contains(&h.path));
                f.truncate(15);
                // the files keep their own order (by name without the extension), after the
                // symbols of an equal score as on master
                v.extend(f);
                v.sort_by_key(|h| std::cmp::Reverse(h.score));
                v
            }
            SearchKind::Structure => {
                let Some(t) = self.tabs.get(self.active) else {
                    return Vec::new();
                };
                index::rank_by(q, t.syms.decls.iter(), |d| &d.name, 200)
                    .into_iter()
                    .map(|(score, d)| Hit {
                        name: match &d.container {
                            Some(c) => format!("{c}.{}", d.name),
                            None => d.name.clone(),
                        },
                        detail: index::describe(&t.syms, d),
                        path: t.path.clone(),
                        offset: d.offset,
                        score,
                    })
                    .collect()
            }
            SearchKind::FindInFiles | SearchKind::GotoLine => Vec::new(),
            SearchKind::Pick => Vec::new(), // filtered in search_window from `pinned`
            SearchKind::Actions => {
                index::rank_by(q, keymap::ALL.iter().enumerate(), |(_, a)| a.label(), 100)
                    .into_iter()
                    .map(|(score, (i, a))| Hit {
                        name: a.label().into(),
                        detail: keymap::text(self.keymap, *a),
                        path: PathBuf::new(),
                        offset: i,
                        score,
                    })
                    .collect()
            }
        }
    }

    // ---------- panels ----------

    /// The head of the Build tab: the Gradle task to run, and Run task (Stop while one runs).
    fn build_controls(&mut self, ui: &mut Ui) {
        let font = egui::TextStyle::Button.resolve(ui.style());
        let combo_w = 170.0;
        let task = theme::elide(ui, &self.gradle_task, &font, combo_w - 40.0);
        let r = egui::ComboBox::from_id_salt("gradle_task")
            .selected_text(format!("{}  {task}", ic::WRENCH))
            .width(combo_w)
            .show_ui(ui, |ui| {
                for t in [
                    "assembleDebug",
                    "installDebug",
                    "testDebugUnitTest",
                    "lint",
                    "detekt",
                    "clean",
                    "stabilityDump",
                ] {
                    if ui.selectable_label(self.gradle_task == t, t).clicked() {
                        self.gradle_task = t.into();
                    }
                }
                ui.separator();
                ui.add(
                    TextEdit::singleline(&mut self.gradle_task)
                        .desired_width(180.0)
                        .hint_text("Any Gradle task"),
                );
            });
        run_ui::name_combo(&r.response, "Gradle task");
        if self.gradle.is_some() {
            if theme::button(ui, true, RichText::new(format!("{}  Stop", ic::STOP)).color(error()))
                .clicked()
                && let Some(r) = self.gradle.as_mut()
            {
                r.stop();
            }
            ui.spinner();
        } else if theme::button(
            ui,
            self.project.is_some(),
            RichText::new(format!("{}  Run task", ic::PLAY)).color(highlight::ok()),
        )
        .on_hover_text("Run the Gradle task")
        .clicked()
        {
            let t = self.gradle_task.clone();
            self.run_gradle(t, &ui.ctx().clone());
        }
    }

    /// Indexing and messages on the left; symbols, the language server and the cursor on the right.
    fn status_bar(&mut self, ui: &mut Ui) {
        let weak = theme::t().weak;
        ui.horizontal(|ui| {
            // the panel buttons moved to the editor's head (Files, Preview); the bottom panel opens
            // from the rooms, the problem count and ⌘4
            ui.spacing_mut().item_spacing.x = 8.0;
            let n = self.problem_count();
            if n > 0 && self.project.is_some() {
                let text = format!("{}  {n} problem{}", ic::WARNING, if n == 1 { "" } else { "s" });
                if theme::button(ui, true, RichText::new(text).color(weak)).on_hover_text("Open the Problems list").clicked() {
                    self.open_bottom(Bottom::Problems);
                }
            }
            if self.indexing.is_some() {
                let p = self.open_progress.lock().unwrap_or_else(|e| e.into_inner());
                let step = OPEN_STEPS.get(p.step).copied().unwrap_or("Done");
                let secs = p.started.map_or(0.0, |s| s.elapsed().as_secs_f32());
                drop(p);
                ui.label(RichText::new(format!("Opening · {step} · {secs:.1} s")).color(weak));
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
            }
            if let Some((report, at)) = &self.slow
                && at.elapsed().as_secs() < 15
            {
                ui.label(RichText::new(format!("{}  {report}", ic::WARNING)).color(warn()))
                    .on_hover_text(
                        "The window was blocked this long. The same line is printed to stderr.",
                    );
            }
            ui.label(RichText::new(&self.status).color(weak));
            // why actions that waited for a save did not run, until dismissed: newest first,
            // the button before them so a long row never pushes it out of the window
            if !self.notices.is_empty() && ui.small_button("Dismiss").clicked() {
                self.notices.clear();
                self.notices_older = 0;
            }
            for (n, times) in self.notices.iter().rev() {
                let n = if *times > 1 {
                    format!("{n} (×{times})")
                } else {
                    n.clone()
                };
                ui.label(RichText::new(n).color(warn()));
            }
            if self.notices_older > 0 {
                ui.label(RichText::new(format!("+{} older", self.notices_older)).color(warn()));
            }
            // actions waiting for a save on its way, each with a way out
            let mut cancel = None;
            for a in &self.after_saves {
                ui.label(RichText::new(format!("Waiting for save: {}", a.what)).color(warn()))
                    .on_hover_text(&a.key);
                if ui
                    .small_button(format!("Cancel {}", a.what))
                    .on_hover_text("Do not run it when the save is done")
                    .clicked()
                {
                    cancel = Some(a.key.clone());
                }
            }
            if let Some(key) = cancel {
                self.cancel_after_saves(&key);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 14.0;
                if let Some(t) = self.tabs.get(self.active) {
                    let before = &t.text[..t.cursor.min(t.text.len())];
                    let line = before.matches('\n').count() + 1;
                    let col = before.len() - before.rfind('\n').map_or(0, |i| i + 1) + 1;
                    ui.label(RichText::new(format!("{line}:{col}")).color(weak));
                }
                match &self.lsp {
                    Some(l) if l.ready => ui.label(
                        RichText::new(format!("{}  {} ready", ic::CHECK_CIRCLE, l.name))
                            .color(highlight::ok()),
                    ),
                    Some(l) => ui.label(RichText::new(format!("{} starting…", l.name)).color(weak)),
                    None => ui
                        .label(RichText::new("Built-in index").color(weak))
                        .on_hover_text(if self.lsp_tried {
                            "No Kotlin language server runs (none found, or it stopped). Completion and \
                             go-to use the built-in index only. Install kotlin-lsp to get more (see README)."
                        } else if self.settings.lsp {
                            "kotlin-lsp starts when a Kotlin or Java file opens."
                        } else {
                            "Completion and go-to use the built-in index only. Turn on kotlin-lsp \
                             in Settings to get more (see README)."
                        }),
                };
                if self.indexing.is_none() {
                    ui.label(
                        RichText::new(format!("{} symbols", self.index.read().symbol_count())).color(weak),
                    );
                }
            });
        });
    }

    /// Switches the Project tree between the Android and the folder view (saved per project).
    fn set_tree_view(&mut self, v: tree::View) {
        self.tree_view = v;
        if let Some(p) = &self.project {
            self.tree = tree::build(p, v);
        }
        self.save_session(true);
    }

    /// Opens the folders down to the active file in the Project tree, selects it and scrolls to it.
    fn locate_file(&mut self) {
        let Some(f) = self.tabs.get(self.active).map(|t| t.path.clone()) else {
            return;
        };
        if self.tree.iter().any(|n| n.contains(&f)) {
            if !self.show_project || self.focus {
                self.toggle_panel(|a| &mut a.show_project);
            }
            self.prs.shown = false;
            self.drawer_before_review = None;
            self.locate = Some((f, 20));
        } else {
            self.status = format!("{} is not in this project's tree", f.display());
        }
    }

    fn project_panel(&mut self, ui: &mut Ui) {
        // the sidebar shows the Project tree or the pull requests
        ui.horizontal(|ui| {
            let mut tabs = theme::Tabs::new(ui, "sidebar");
            for (prs, label) in [
                (false, format!("{}  Project", ic::TREE_STRUCTURE)),
                (true, format!("{}  Pull requests", ic::GIT_PULL_REQUEST)),
            ] {
                if tabs.tab(ui, self.prs.shown == prs, label).clicked() && self.prs.shown != prs {
                    self.prs.shown = prs;
                    self.drawer_before_review = None; // the user picked the other tab
                }
            }
            tabs.finish(ui);
        });
        if self.prs.shown {
            self.prs_panel(ui);
            return;
        }
        ui.horizontal(|ui| {
            theme::section(ui, ic::TREE_STRUCTURE, "Project");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let tip = format!(
                    "{}  {}",
                    Action::LocateFile.label(),
                    keymap::text(self.keymap, Action::LocateFile)
                );
                if ui
                    .add_enabled(
                        !self.tabs.is_empty(),
                        egui::Button::new(ic::CROSSHAIR).frame(false),
                    )
                    .on_hover_text(tip)
                    .clicked()
                {
                    self.locate_file();
                }
                let tip = format!(
                    "{}  {}",
                    Action::NewFile.label(),
                    keymap::text(self.keymap, Action::NewFile)
                );
                if ui
                    .add_enabled(
                        self.project.is_some(),
                        egui::Button::new(ic::FILE_PLUS).frame(false),
                    )
                    .on_hover_text(tip)
                    .clicked()
                {
                    self.new_file(None);
                }
            });
        });
        if self.project.is_none() {
            if self.indexing.is_some() {
                skeleton_lines(ui.painter(), ui.available_rect_before_wrap().shrink2(egui::vec2(10.0, 6.0)), 12);
            } else {
                ui.label("Open an Android project folder (the one with settings.gradle).");
            }
            return;
        }
        let status: tree::StatusMap = self
            .git
            .changes
            .as_ref()
            .map(|c| c.working.iter().map(|w| (w.path.clone(), w.code)).collect())
            .unwrap_or_default();
        // view switch and file filter
        ui.horizontal(|ui| {
            let mut tabs = theme::Tabs::new(ui, "tree-view");
            for v in [tree::View::Android, tree::View::Project] {
                if tabs.tab(ui, self.tree_view == v, v.name()).clicked() && self.tree_view != v {
                    self.set_tree_view(v);
                }
            }
            tabs.finish(ui);
        });
        ui.add(
            egui::TextEdit::singleline(&mut self.tree_filter)
                .desired_width(f32::INFINITY)
                .hint_text(format!("{}  Filter files", ic::MAGNIFYING_GLASS)),
        );
        let mut open = None;
        let active = self.tabs.get(self.active).map(|t| t.path.clone());
        let locate = self.locate.as_ref().map(|(f, _)| f.clone());
        let new_in = std::cell::Cell::new(None);
        // the guard borrows a handle, not `self`; it ends with the tree, before files open
        let shared = self.index.clone();
        let index = shared.read();
        let sel = tree::Sel {
            active: active.as_deref(),
            locate: locate.as_deref(),
            status: &status,
            syms: &index.files,
            new_in: &new_in,
        };
        let root = self.root();
        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.tree_filter.trim().is_empty() {
                    tree::show(ui, &self.tree, sel, &mut open);
                    return;
                }
                // a flat list of matching files, like Android Studio's speed search
                let files = self
                    .project
                    .as_ref()
                    .map_or(&[][..], |p| p.files.as_slice());
                let hits = tree::filter(files, self.tree_filter.trim(), 300);
                if hits.is_empty() {
                    ui.label(RichText::new("No file matches").color(theme::t().weak));
                }
                for f in hits {
                    let dir = f
                        .parent()
                        .and_then(|d| d.strip_prefix(&root).ok())
                        .map(|d| d.display().to_string())
                        .unwrap_or_default();
                    let name = f
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let (icon, tint) = assist::kind_icon(f, index.files.get(f).map(|s| &**s));
                    let mut job = egui::text::LayoutJob::default();
                    let fmt = |color| egui::TextFormat {
                        font_id: FontId::proportional(13.0),
                        color,
                        ..Default::default()
                    };
                    job.append(icon, 0.0, fmt(tint));
                    job.append(&format!("  {name}"), 0.0, fmt(theme::t().text));
                    let r = ui.horizontal(|ui| {
                        let r = ui.selectable_label(sel.active == Some(f.as_path()), job);
                        ui.label(RichText::new(dir).color(theme::t().weak).small());
                        r
                    });
                    if r.inner.clicked() {
                        open = Some(f.clone());
                    }
                }
            });
        drop(index);
        // the folders open with an animation, so keep scrolling to the file until it ends
        if let Some((_, frames)) = &mut self.locate {
            *frames = frames.saturating_sub(1);
            if *frames == 0 {
                self.locate = None;
            }
            ui.ctx().request_repaint();
        }
        if let Some(f) = open {
            self.open_file(&f, None);
        }
        if let Some(dir) = new_in.take() {
            self.new_file(Some(dir));
        }
    }

    /// No project open: a big Open button and the recent projects.
    fn welcome(&mut self, ui: &mut Ui) {
        let t = theme::t();
        let mut open = None;
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.22).max(24.0));
            ui.label(
                RichText::new("Droid Lite")
                    .size(28.0)
                    .strong()
                    .color(t.text),
            );
            ui.label(RichText::new("A light editor for Android and Kotlin").color(t.weak));
            ui.add_space(18.0);
            let button = egui::Button::new(
                RichText::new(format!("{}  Open project…", ic::FOLDER_OPEN))
                    .size(14.0),
            )
            .min_size(egui::vec2(200.0, 34.0)); // the usual button: an edge at rest, a fill on hover
            if ui.add(button).clicked() {
                open = rfd::FileDialog::new()
                    .set_title("Open an Android project folder")
                    .pick_folder();
            }
            ui.label(
                RichText::new("or drop a project folder on this window")
                    .small()
                    .color(t.weak),
            );
            let recent = recent_projects();
            if !recent.is_empty() {
                ui.add_space(26.0);
                ui.allocate_ui(egui::vec2(460.0_f32.min(ui.available_width()), 0.0), |ui| {
                    theme::section(ui, ic::CLOCK_COUNTER_CLOCKWISE, "Recent projects");
                    for p in recent {
                        let name = p
                            .file_name()
                            .map_or(String::new(), |n| n.to_string_lossy().into_owned());
                        let home = std::env::var("HOME").unwrap_or_default();
                        let shown = p.display().to_string().replacen(&home, "~", 1);
                        if theme::problem_row(ui, ic::FOLDER_SIMPLE, t.weak, &name, &shown)
                            .clicked()
                        {
                            open = Some(p);
                        }
                    }
                });
            }
        });
        if let Some(dir) = open {
            self.open_project(&dir, &ui.ctx().clone());
        }
    }

    /// While a project opens: its name, the step under way above the thin bar, then the plain list of
    /// steps (redesign B, picture B2-9). No card and no skeleton.
    fn opening_view(&self, ui: &mut Ui) {
        let t = theme::t();
        let (name, step, files, started) = {
            let p = self.open_progress.lock().unwrap_or_else(|e| e.into_inner());
            (p.name.clone(), p.step, p.files, p.started)
        };
        let n = OPEN_STEPS.len();
        let secs = started.map_or(0.0, |s| s.elapsed().as_secs_f32());
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
        let width = ui.available_width().clamp(0.0, 640.0);
        ui.add_space(ui.available_height() * 0.26);
        ui.vertical_centered(|ui| {
            ui.allocate_ui(egui::vec2(width, ui.available_height()), |ui| {
                ui.set_width(width);
                ui.with_layout(egui::Layout::top_down(Align::Min), |ui| {
                    ui.label(RichText::new(format!("Opening {name}")).size(24.0).color(t.text));
                    ui.add_space(6.0);
                    let label = match OPEN_STEPS.get(step) {
                        Some(now) => format!("Step {} of {n}: {now}", step + 1),
                        None => format!("All {n} steps done"),
                    };
                    ui.horizontal(|ui| {
                        // the time keeps its place in a narrow window; the step is cut with …
                        ui.scope(|ui| {
                            ui.set_max_width((width - 64.0).max(0.0));
                            ui.add(egui::Label::new(RichText::new(&label).color(t.text)).truncate());
                        });
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            ui.label(RichText::new(format!("{secs:.1} s")).color(t.weak));
                        });
                    });
                    ui.add_space(4.0);
                    thin_bar(ui, width, Some(step as f32 / n as f32), &label);
                    ui.add_space(14.0);
                    for (i, label) in OPEN_STEPS.iter().enumerate() {
                        let (mark, color) = match i.cmp(&step) {
                            std::cmp::Ordering::Less => (ic::CHECK, t.ok),
                            std::cmp::Ordering::Equal => ("›", t.text),
                            std::cmp::Ordering::Greater => ("", t.weak),
                        };
                        ui.horizontal(|ui| {
                            ui.set_min_height(22.0);
                            ui.add_sized([18.0, 18.0], egui::Label::new(RichText::new(mark).color(color)));
                            let text = if i == step { t.text } else { t.weak };
                            ui.scope(|ui| {
                                ui.set_max_width((width - 18.0 - 90.0).max(0.0)); // room for the count
                                ui.add(egui::Label::new(RichText::new(*label).color(text)).truncate());
                            });
                            if i == 0 && files > 0 {
                                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(RichText::new(format!("{files} files")).color(t.weak));
                                });
                            }
                        });
                    }
                });
            });
        });
    }

    fn editor(&mut self, ui: &mut Ui) {
        self.refresh_annotations();
        let mut request: Option<gutter::Request> = None;
        let km = self.keymap;
        if self.project.is_none() && self.indexing.is_none() {
            self.welcome(ui);
            return;
        }
        if self.project.is_none() {
            self.opening_view(ui);
            return;
        }
        let mut close = None;
        let mut select = None;
        // back and forward, the open files, then Refactor (the old toolbar's, where B2-1 has them)
        ui.horizontal(|ui| {
            ui.visuals_mut().widgets.inactive.bg_stroke = egui::Stroke::NONE;
            // in a short row the tabs keep the room; ⌘[ and ⌘] still go back and forward
            let nav = ui.available_width() >= 320.0;
            let files = RichText::new(format!("{}  Files", ic::FOLDER_SIMPLE));
            let files_tip = format!("Project files  {}", keymap::text(km, Action::ToggleProject));
            if header_toggle(ui, self.show_project && !self.prs.shown, files).on_hover_text(files_tip).clicked() {
                self.toggle_files();
            }
            if nav && theme::button(ui, !self.history.is_empty(), ic::ARROW_LEFT)
                .on_hover_text("Back  ⌘[")
                .clicked()
            {
                self.back();
            }
            if nav && theme::button(ui, !self.forward.is_empty(), ic::ARROW_RIGHT)
                .on_hover_text("Forward  ⌘]")
                .clicked()
            {
                self.fwd();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let tip = format!("File outline  {}", keymap::text(km, Action::Structure));
                if header_toggle(ui, false, RichText::new("Structure")).on_hover_text(tip).clicked() {
                    let ctx = ui.ctx().clone();
                    self.run(Action::Structure, &ctx);
                }
                self.refactor_menu(ui);
                let on = self.show_right && self.right == Right::Compose;
                let tip = format!("Compose preview  {}", keymap::text(km, Action::ToggleRight));
                if header_toggle(ui, on, RichText::new("Preview")).on_hover_text(tip).clicked() {
                    self.toggle_preview();
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    egui::ScrollArea::horizontal()
                        .id_salt("tabs")
                        .min_scrolled_width(0.0) // a very short row: no overlap with Refactor
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                // a tab that became active is scrolled into view once, again when
                                // its Merged Manifest button comes (a worker decides it later)
                                let shown_id = ui.scope_id().with("tab_in_view");
                                let shown: Option<(PathBuf, bool)> = ui.data(|d| d.get_temp(shown_id));
                                for (i, t) in self.tabs.iter().enumerate() {
                                    let start = ui.cursor().min;
                                    let merged = i == self.active && self.merged_manifest_selected();
                                    let (clicked, closed) = tab_widget(ui, t, i == self.active && !merged);
                                    if clicked {
                                        select = Some((i, None));
                                    }
                                    let has_merged = i == self.active && !t.readonly && self.manifest_tab_available(&t.path);
                                    if has_merged && ui.selectable_label(merged, "Merged Manifest").clicked() {
                                        select = Some((i, Some(t.path.clone())));
                                    }
                                    if closed {
                                        close = Some(i);
                                    }
                                    if i == self.active {
                                        let rect = egui::Rect::from_min_max(start, ui.min_rect().right_bottom());
                                        let key = (t.path.clone(), has_merged);
                                        if shown.as_ref() != Some(&key) {
                                            ui.scroll_to_rect_animation(
                                                rect,
                                                None,
                                                egui::style::ScrollAnimation::none(),
                                            );
                                            ui.data_mut(|d| d.insert_temp(shown_id, key));
                                        }
                                    }
                                }
                            });
                        });
                });
            });
        });
        if self.tabs.is_empty() {
            self.completion = None; // its tab is gone (closed while the list was open)
            ui.centered_and_justified(|ui| {
                let km = self.keymap;
                let line = [
                    Action::GotoClass,
                    Action::GotoFile,
                    Action::Everywhere,
                    Action::Recent,
                    Action::GotoDefinition,
                    Action::References,
                    Action::Shortcuts,
                ]
                .iter()
                .map(|a| format!("{}  {}", a.label(), keymap::text(km, *a)))
                .collect::<Vec<_>>()
                .join("\n");
                ui.label(RichText::new(line).color(crate::theme::t().weak));
            });
            return;
        }
        if let Some(i) = close {
            self.close_tab(i);
            return;
        }
        if let Some((i, merged)) = select {
            self.active = i;
            self.select_merged_manifest(merged);
            self.nav += 1; // the user's click: a jump still waiting is dropped
        }
        if self.merged_manifest_selected() {
            self.merged_manifest(ui);
            return;
        }
        let crumb_id = self.breadcrumb(ui);
        self.disk_banner(ui);
        if self.tabs[self.active].dirty() {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Unsaved changes")
                        .color(crate::theme::t().weak)
                        .small(),
                );
                if ui
                    .small_button(format!("{}  Save  ⌘S", ic::FLOPPY_DISK))
                    .clicked()
                {
                    self.save();
                }
                if ui
                    .small_button(format!("{}  Revert", ic::ARROW_COUNTER_CLOCKWISE))
                    .clicked()
                {
                    self.revert();
                }
            });
        }
        ui.separator();

        // keys the completion popup owns, only while it lists something: an empty one (the
        // server not answered yet) must not eat Enter
        let (mut accept, mut esc) = (false, false);
        if self.completion.is_some() && !self.completion_here() {
            // the cursor left the word: accepting would replace the wrong range
            self.completion = None;
        }
        let editor = egui::Id::unique(("editor", &self.tabs[self.active].path));
        let focused = ui.memory(|m| m.has_focus(editor));
        if let Some(c) = self
            .completion
            .as_mut()
            .filter(|c| focused && !c.items.is_empty())
        {
            if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
                c.selected = (c.selected + 1).min(c.items.len().saturating_sub(1));
            }
            if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
                c.selected = c.selected.saturating_sub(1);
            }
            accept = ui.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::Enter)
                    || i.consume_key(Modifiers::NONE, Key::Tab)
            });
            esc = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        }
        if esc {
            self.completion = None;
        }
        if accept {
            self.accept_completion();
        }
        self.editor_keys(ui);
        self.find_bar(ui);

        let font = FontId::monospace(crate::theme::font_size());
        let row_h = ui.fonts_mut(|f| f.row_height(&font));
        // a running checkout may rewrite the file: no edits until it ends
        let locked = self.checkout_busy();
        let tab = &mut self.tabs[self.active];
        tab.follow_edits();
        // a full re-colour made in a key's frame used marks for the text before the key: do it again
        let pre_key = tab.recolor.then(|| tab.text.clone());
        let diag_gen = tab.diag_gen;
        let id = egui::Id::unique(("editor", &tab.path));
        let mut marks: Vec<(std::ops::Range<usize>, Color32)> = tab
            .lints
            .iter()
            .map(|l| {
                (
                    l.offset..l.offset + l.len,
                    if l.severity == Severity::Warning {
                        warn()
                    } else {
                        info()
                    },
                )
            })
            .collect();
        let build: Vec<(usize, u8, String)> = self
            .build_problems
            .get(&tab.path)
            .into_iter()
            .flatten()
            .map(|(l, c, sev, m)| {
                (
                    lsp::offset(&tab.text, l.saturating_sub(1), c.saturating_sub(1)),
                    *sev,
                    m.clone(),
                )
            })
            .collect();
        marks.extend(build.iter().map(|(o, s, _)| {
            (
                *o..word_bounds(&tab.text, *o).1.max(o + 1),
                if *s == 1 { error() } else { warn() },
            )
        }));
        // the diagnostics move with each edit as `patch` moves their colours: keyed on their set
        let fixed_marks = marks.len();
        marks.extend(
            tab.diagnostics
                .iter()
                .filter(|(r, _, _)| !r.is_empty()) // all its text deleted: `job` would underline the word around it
                .map(|(r, s, _)| (r.clone(), if *s == 1 { error() } else { warn() })),
        );
        list_line_problems(tab, &build);
        // background highlights: find matches and the bracket pair at the cursor
        let mut bg: Vec<(std::ops::Range<usize>, Color32)> = Vec::new();
        if let Some(bar) = &self.find {
            for (i, m) in bar.matches.iter().enumerate() {
                bg.push((
                    m.clone(),
                    if i == bar.current {
                        // opaque: its dark letters read the same on any row (added, changed, current)
                        Color32::from_rgb(0xE0, 0xA0, 0x30)
                    } else {
                        Color32::from_rgba_unmultiplied(0xE0, 0xA0, 0x30, 50)
                    },
                ));
            }
        }
        if tab.bracket.0 != tab.rev || tab.bracket.1 != tab.cursor {
            tab.bracket = (
                tab.rev,
                tab.cursor,
                edit::matching_bracket(&tab.text, tab.cursor),
            );
        }
        if let Some((a, b)) = tab.bracket.2 {
            bg.push((
                a..a + 1,
                Color32::from_rgba_unmultiplied(0x58, 0x9D, 0xF6, 70),
            ));
            bg.push((
                b..b + 1,
                Color32::from_rgba_unmultiplied(0x58, 0x9D, 0xF6, 70),
            ));
        }
        bg.sort_by_key(|(r, _)| r.start);
        let lines = tab.text.matches('\n').count() + 1;
        let char_w = ui.fonts_mut(|f| f.glyph_width(&font, '0'));
        let gutter_w = char_w * lines.to_string().len().max(3) as f32 + 18.0;
        let blame = tab.git.blame.clone();
        let hunks = tab.git.hunks.clone();
        let branch_hunks = tab.git.branch_hunks.clone();
        let mut revert_hunk: Option<usize> = None;
        let show_column = self.git.show_column;
        // plugin test cases named on a line get a ▶ link like JUnit tests
        let plugin_lenses: Vec<gutter::Lens> = {
            let lines: Vec<&str> = tab.text.split('\n').collect();
            self.tests
                .marks_at(&tab.path)
                .into_iter()
                .filter(|(l, _)| *l < lines.len())
                .map(|(l, m)| {
                    let names: Vec<&str> = m
                        .iter()
                        .map(|&i| self.tests.marks[i].label.as_str())
                        .collect();
                    let (short, tip) = match names[..] {
                        [one] => (one.to_string(), format!("Run {one}")),
                        _ => (
                            format!("{} cases", names.len()),
                            format!("Run a case: {}", names.join(", ")),
                        ),
                    };
                    let short = format!("{}  {short}", ic::PLAY);
                    gutter::Lens::new(l, lines[l], vec![(short, tip, gutter::Request::Tests(m))])
                })
                .collect()
        };
        let mut lens_lines: Vec<usize> = tab
            .annotations
            .iter()
            .flat_map(|a| a.lenses.iter())
            .chain(&plugin_lenses)
            .map(|l| l.line)
            .collect();
        lens_lines.sort_unstable();
        lens_lines.dedup();
        let lens_h = gutter::lens_height(row_h);
        // Diff on: the older version beside the editor, its removed lines as room in the editor
        let diff = tab.diff.on.then(|| tab.diff.view.clone()).flatten();
        let diff_scroll = tab.diff.scroll;
        let flash = tab.diff.flash_now();
        if flash.is_some() {
            ui.ctx().request_repaint();
        }
        let mut room: Vec<(usize, f32)> = lens_lines.iter().map(|&l| (l, lens_h)).collect();
        if let Some(v) = &diff {
            room.extend(v.room.iter().map(|&(l, n)| (l, n as f32 * row_h)));
            room.sort_by_key(|(l, _)| *l);
        }
        let room_key = room.iter().fold(0x51u64, |h, (l, r)| {
            h.rotate_left(5) ^ *l as u64 ^ (u64::from(r.to_bits()) << 32)
        });
        let mut open_commit: Option<String> = None;
        let Tab {
            text,
            cache,
            recolor,
            goto,
            caret,
            select,
            cursor,
            selection,
            lints,
            diagnostics,
            diag_text,
            diag_set,
            line_problems,
            annotations,
            readonly,
            ..
        } = tab;
        let marks_key = marks[..fixed_marks].iter().chain(bg.iter()).fold(diag_gen, |h, (r, c)| {
            h.rotate_left(7)
                ^ (r.start as u64)
                ^ ((r.end as u64) << 20)
                ^ u64::from(c.to_array()[0])
        });
        let mut layouter = |ui: &Ui, buf: &dyn egui::TextBuffer, _w: f32| {
            let s = buf.as_str();
            let key = hash(s) ^ marks_key ^ u64::from(ui.ctx().pixels_per_point().to_bits());
            // epaint clears its galley cache when it clears a full glyph atlas, and our kept galleys
            // then point into the old atlas: a tiny job laid out each frame comes back as the same
            // galley only while that cache was kept
            let probe = ui.fonts_mut(|f| f.layout_job(egui::text::LayoutJob::single_section("\u{2063}".into(), Default::default())));
            let atlas_kept = cache.as_ref().is_some_and(|c| std::sync::Arc::ptr_eq(&c.probe, &probe));
            match cache.as_mut() {
                Some(c) if c.key == key && !*recolor && atlas_kept => {}
                // typing: patch the colours at the edit, re-colour fully once analysis settles
                Some(c) if c.job.text != s && !*recolor && atlas_kept => {
                    let span = highlight::patch(&mut c.job, s);
                    let ppp = ui.ctx().pixels_per_point();
                    c.galley = ui.fonts_mut(|f| highlight::layout_lines(f, ppp, &c.job, &mut c.lines, Some(span)));
                    c.key = key;
                }
                _ => {
                    let job = highlight::job(s, font.clone(), &marks, &bg);
                    let mut lines = Vec::new();
                    let ppp = ui.ctx().pixels_per_point();
                    let galley = ui.fonts_mut(|f| highlight::layout_lines(f, ppp, &job, &mut lines, None));
                    let again = pre_key.as_deref().is_some_and(|p| p != s);
                    *cache = Some(EditorCache {
                        key,
                        job,
                        galley,
                        lines,
                        probe,
                        shown: None,
                    });
                    *recolor = again;
                }
            }
            let Some(c) = cache.as_mut() else {
                return ui.fonts_mut(|f| f.layout_job(Default::default()));
            };
            if room.is_empty() {
                return c.galley.clone();
            }
            // room for the link rows and diff spacers, made again only when the text or rows change
            let k = c.key ^ room_key;
            if c.shown.as_ref().is_none_or(|(sk, _)| *sk != k) {
                let g = gutter::with_room(&c.galley, &room);
                c.shown = Some((k, std::sync::Arc::new(g)));
            }
            c.shown.as_ref().map(|(_, g)| g.clone()).expect("set above")
        };
        let mut changed = false;
        // the user moved the caret (an app-made move comes through `goto`)
        let mut user_moved = false;
        let mut hover_word: Option<HoverWord> = None;
        let mut cmd_click = false;
        let mut popup_pos = None;
        // Diff on: the older version in the left half, the editor in the right half
        let split = diff.as_ref().map(|_| {
            let full = ui.available_rect_before_wrap();
            let half = (full.width() / 2.0).floor();
            (full, full.with_max_x(full.left() + half))
        });
        // the left column scrolls the editor (both sides move together)
        let wheel = split
            .filter(|(_, left)| ui.rect_contains_pointer(*left))
            .map(|_| ui.input(|i| i.smooth_scroll_delta))
            .filter(|d| *d != egui::Vec2::ZERO);
        let mut right_ui = split.map(|(full, left)| {
            ui.new_child(egui::UiBuilder::new().max_rect(full.with_min_x(left.right() + 1.0)))
        });
        let host: &mut Ui = match right_ui.as_mut() {
            Some(r) => r,
            None => &mut *ui,
        };
        let mut placed: Option<(std::sync::Arc<egui::Galley>, egui::Pos2)> = None;
        let scrolled = diff_view::follow_wheel(egui::ScrollArea::both(), wheel, diff_scroll)
            .id_salt(id)
            .auto_shrink([false, false])
            .show(host, |ui| {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    let blame_rect = show_column.then(|| {
                        ui.allocate_exact_size(
                            egui::vec2(git_ui::COLUMN_WIDTH, row_h * lines as f32),
                            egui::Sense::hover(),
                        )
                        .0
                    });
                    let (gutter, _) = ui.allocate_exact_size(
                        egui::vec2(gutter_w, row_h * lines as f32),
                        egui::Sense::hover(),
                    );
                    // filled in after layout, so it sits under the text
                    let line_bg = ui.painter().add(egui::Shape::Noop);
                    let diff_bg = ui.painter().add(egui::Shape::Noop);
                    // library sources (and any file while a checkout runs): a read-only copy keeps
                    // selection and navigation, drops edits
                    let ro_copy = (*readonly || locked).then(|| text.clone());
                    let mut ro_str: &str = ro_copy.as_deref().unwrap_or("");
                    let buffer: &mut dyn egui::TextBuffer = if ro_copy.is_some() {
                        &mut ro_str
                    } else {
                        &mut *text
                    };
                    let out = TextEdit::multiline(buffer)
                        .id(id)
                        .code_editor()
                        .lock_focus(true)
                        .frame(egui::Frame::NONE)
                        .margin(egui::Margin::ZERO)
                        .desired_width(f32::INFINITY)
                        .desired_rows(lines.max(30))
                        .layouter(&mut layouter)
                        .show(ui);
                    // the breadcrumb names the editor for screen readers
                    let _ = out.response.response.clone().labelled_by(crumb_id);
                    if let Some(c) = caret.take() {
                        // after an edit command: move the cursor, let the editor keep it in view
                        let c = c.min(text.len());
                        let mut st = out.state.clone();
                        st.cursor
                            .set_char_range(Some(CCursorRange::one(CCursor::new(
                                text[..c].chars().count(),
                            ))));
                        st.store(ui.ctx(), id);
                        out.response.request_focus();
                        *cursor = c;
                        *selection = c..c;
                    } else if let Some(mut target) = goto.take() {
                        // an offset kept from another text (history, a stub read again) stays inside a letter
                        target = target.min(text.len());
                        while !text.is_char_boundary(target) {
                            target -= 1;
                        }
                        let ci = text[..target].chars().count();
                        let mut st = out.state.clone();
                        // a selection start on a letter boundary too, the same for egui and the tab
                        let picked = select.take().map(|r| {
                            let mut a = r.start.min(target);
                            while !text.is_char_boundary(a) {
                                a -= 1;
                            }
                            a..target
                        });
                        let range = match &picked {
                            Some(r) => CCursorRange::two(
                                CCursor::new(text[..r.start].chars().count()),
                                CCursor::new(ci),
                            ),
                            None => CCursorRange::one(CCursor::new(ci)),
                        };
                        st.cursor.set_char_range(Some(range));
                        st.store(ui.ctx(), id);
                        out.response.request_focus();
                        let r = out
                            .galley
                            .pos_from_cursor(CCursor::new(ci))
                            .translate(out.galley_pos.to_vec2());
                        ui.scroll_to_rect(
                            r.expand2(egui::vec2(0.0, row_h * 6.0)),
                            Some(Align::Center),
                        );
                        *cursor = target;
                        // a find match stays selected; a plain jump has no selection
                        *selection = picked.unwrap_or(target..target);
                    } else if let Some(r) = out.cursor_range {
                        let at = byte_of_char(text, r.primary.index.0);
                        user_moved |= at != *cursor;
                        *cursor = at;
                        let other = byte_of_char(text, r.secondary.index.0);
                        *selection = (*cursor).min(other)..(*cursor).max(other);
                        popup_pos = Some(
                            out.galley
                                .pos_from_cursor(r.primary)
                                .translate(out.galley_pos.to_vec2())
                                .left_bottom(),
                        );
                    }
                    let cursor_line = text[..(*cursor).min(text.len())].matches('\n').count();
                    let theme = crate::theme::t();
                    if let Some(row) = out.galley.rows.get(cursor_line) {
                        let y = out.galley_pos.y + row.pos.y;
                        let r = egui::Rect::from_min_max(
                            egui::pos2(gutter.left(), y),
                            egui::pos2(ui.clip_rect().right(), y + row_h),
                        );
                        ui.painter().set(
                            line_bg,
                            egui::Shape::rect_filled(r, 0.0, theme.current_line),
                        );
                    }
                    paint_line_numbers(
                        ui,
                        &out.galley,
                        out.galley_pos,
                        gutter,
                        cursor_line,
                        &font,
                        theme,
                    );
                    if let Some(v) = &diff {
                        let at = diff_view::Placed {
                            galley: &out.galley,
                            pos: out.galley_pos,
                            row_h,
                            lens: &lens_lines,
                            lens_h,
                        };
                        let shapes = diff_view::new_side(
                            v,
                            &at,
                            gutter.right(),
                            ui.clip_rect(),
                            flash.as_ref(),
                        );
                        ui.painter().set(diff_bg, egui::Shape::Vec(shapes));
                        placed = Some((out.galley.clone(), out.galley_pos));
                    }
                    let aids = ScopeView {
                        text,
                        galley: &out.galley,
                        galley_pos: out.galley_pos,
                        gutter,
                        row_h,
                        char_w,
                        font: &font,
                    };
                    let (sticky, sticky_bottom) = aids.paint(ui);
                    if let Some(o) = sticky {
                        *goto = Some(o);
                        user_moved = true; // a click on a sticky line
                    }
                    // dim branch bars first: the bright uncommitted ones paint over them
                    if let Some(h) = &branch_hunks {
                        git_ui::paint_changes(ui, h, true, gutter, &out.galley, out.galley_pos);
                    }
                    if let Some(h) = &hunks {
                        revert_hunk = git_ui::paint_changes(
                            ui,
                            h,
                            false,
                            gutter,
                            &out.galley,
                            out.galley_pos,
                        );
                    }
                    if let Some(rect) = blame_rect
                        && let Some(sha) = git_ui::blame_column(
                            ui,
                            blame.as_deref(),
                            rect,
                            &out.galley,
                            out.galley_pos,
                            row_h,
                        )
                    {
                        open_commit = Some(sha);
                    }
                    // the right end of what is painted after each line, so the next thing goes after it
                    let mut rights: HashMap<usize, f32> = HashMap::new();
                    let lenses = annotations
                        .iter()
                        .flat_map(|a| a.lenses.iter())
                        .chain(&plugin_lenses);
                    if let Some(r) = gutter::paint_lenses(
                        ui,
                        lenses,
                        &out.galley,
                        out.galley_pos,
                        char_w,
                        lens_h,
                    ) {
                        request = Some(r);
                    }
                    if let Some(a) = annotations.as_ref() {
                        gutter::paint_swatches(ui, a, &out.galley, out.galley_pos, &mut rights);
                        gutter::paint_badges(ui, a, &out.galley, out.galley_pos, &mut rights);
                    }
                    gutter::paint_line_problems(
                        ui,
                        &line_problems.1,
                        &out.galley,
                        out.galley_pos,
                        sticky_bottom,
                        &mut rights,
                    );
                    let badge_right = rights.get(&cursor_line).copied();
                    if let Some(b) = &blame
                        && let Some(sha) = git_ui::paint_inline_blame(
                            ui,
                            b,
                            &out.galley,
                            out.galley_pos,
                            cursor_line,
                            badge_right,
                        )
                    {
                        open_commit = Some(sha);
                    }
                    // right-click: move the cursor there (unless inside the selection), then the menu
                    let resp = &out.response.response;
                    if resp.secondary_clicked()
                        && let Some(p) = resp.interact_pointer_pos()
                    {
                        let b = byte_of_char(
                            text,
                            out.galley.cursor_from_pos(p - out.galley_pos).index.0,
                        );
                        if !(selection.start..=selection.end).contains(&b)
                            || selection.start == selection.end
                        {
                            *goto = Some(b);
                        }
                    }
                    let has_selection = selection.start != selection.end;
                    resp.context_menu(|ui| {
                        if let Some(r) = gutter::context_menu(ui, km, has_selection) {
                            request = Some(r);
                        }
                    });
                    changed = out.response.changed();
                    // ⌘-click (Mac) or Ctrl-click (Eclipse / Windows habit) opens the declaration,
                    // matching the ⌘ / Ctrl hover underline
                    cmd_click = out.response.clicked()
                        && ui.input(|i| i.modifiers.command || i.modifiers.ctrl);
                    // hover a problem to read it
                    if let Some(pos) = out.response.hover_pos() {
                        let c = out.galley.cursor_from_pos(pos - out.galley_pos);
                        let b = byte_of_char(text, c.index.0);
                        // a key typed in this frame edited after `follow_edits`: read the ranges as it will move them
                        let stale = !diagnostics.is_empty() && **diag_text != **text;
                        // checked once here, never per problem: an undo back to the text the set came for
                        let undo = stale && **text == diag_set.0;
                        let span = (stale && !undo).then(|| highlight::edit_span(diag_text, text));
                        let at = |i: usize, r: &std::ops::Range<usize>| match span {
                            _ if undo => diag_set.1.get(i).cloned().unwrap_or_default(),
                            Some(sp) => highlight::shift(r, sp, diag_text.len()).0,
                            None => r.clone(),
                        };
                        let msgs: Vec<String> = lints
                            .iter()
                            .filter(|l| (l.offset..l.offset + l.len).contains(&b))
                            .map(|l| format!("[{}] {}", l.rule, l.message))
                            .chain(
                                diagnostics
                                    .iter()
                                    .enumerate()
                                    .filter(|(i, (r, _, _))| at(*i, r).contains(&b))
                                    .map(|(_, (_, _, m))| m.clone()),
                            )
                            .collect();
                        if !msgs.is_empty() {
                            out.response.response.clone().on_hover_text(msgs.join("\n"));
                        } else if ui.input(|i| i.modifiers.command || i.modifiers.ctrl)
                            && let Some((a, w)) = typing::word_at(text, b)
                        {
                            // ⌘ / Ctrl held: the name becomes a link with a card about it
                            let chars = |o: usize| CCursor::new(text[..o].chars().count());
                            let r0 = out
                                .galley
                                .pos_from_cursor(chars(a))
                                .translate(out.galley_pos.to_vec2());
                            let r1 = out
                                .galley
                                .pos_from_cursor(chars(w))
                                .translate(out.galley_pos.to_vec2());
                            ui.painter().hline(
                                r0.left()..=r1.left(),
                                r0.bottom() - 1.0,
                                egui::Stroke::new(1.5, crate::theme::t().link),
                            );
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            hover_word = Some((
                                text[a..w].to_string(),
                                a,
                                crate::resources::reference_at(text, a, w),
                                out.response.response.clone(),
                            ));
                        }
                    }
                });
            });
        if let Some((full, left)) = split {
            ui.advance_cursor_after_rect(full);
            if let (Some(v), Some((galley, pos))) = (&diff, &placed) {
                let at = diff_view::Placed {
                    galley,
                    pos: *pos,
                    row_h,
                    lens: &lens_lines,
                    lens_h,
                };
                diff_view::paint_old(
                    ui,
                    left,
                    v,
                    &at,
                    scrolled.state.clamped_offset().x,
                    &font,
                    flash.as_ref(),
                );
            }
            let line = egui::Stroke::new(1.0, crate::theme::t().border);
            ui.painter().vline(left.right() + 0.5, full.y_range(), line);
        }
        tab.diff.scroll = scrolled.state.clamped_offset();
        tab.diff.left = split.map(|(_, left)| left);
        let path = tab.path.clone();
        if changed || user_moved {
            self.nav += 1;
        }
        if changed {
            // analysis, the index and kotlin-lsp catch up after a typing pause (see `settle`)
            tab.mark_edited();
            self.update_completion(false);
        }
        if let Some((word, at, res_ref, resp)) = hover_word {
            resp.on_hover_ui_at_pointer(|ui| match res_ref {
                Some((kind, name)) => self.resource_card(ui, &kind, &name),
                None => self.hover_card(ui, &word, at),
            });
        }
        if cmd_click {
            self.nav += 1;
            self.goto_definition();
        }
        if let (Some(i), Some(h)) = (revert_hunk, hunks) {
            self.revert_hunk(&h[i]);
        }
        if let Some(sha) = open_commit {
            self.open_commit(&sha, &path, &ui.ctx().clone());
        }
        if let Some(r) = request {
            self.handle(r, &ui.ctx().clone());
        }
        if popup_pos.is_some() {
            self.caret_pos = popup_pos;
        }
        // a click on the popup takes the editor's focus (egui surrenders it on a click elsewhere)
        // before the popup is drawn: keep it at the last caret so that click still lands
        self.completion_popup(ui, popup_pos.or(self.caret_pos), id);
    }

    fn update_completion(&mut self, forced: bool) {
        let t = &self.tabs[self.active];
        let (start, _) = word_bounds(&t.text, t.cursor);
        let prefix = &t.text[start..t.cursor.min(t.text.len())];
        let after_dot = t.text[..start].ends_with('.');
        if prefix.is_empty() && !after_dot && !forced {
            self.completion = None;
            return;
        }
        if !forced && !after_dot && prefix.len() < 2 {
            self.completion = None;
            return;
        }
        let mut items: Vec<Item> = Vec::new();
        if !after_dot {
            let imported: Vec<&str> = t.syms.imports.iter().map(|s| &**s).collect();
            for h in self.index.read().complete(prefix, 40) {
                let fq = self.index.read().import_for(&h.name);
                let pkg = fq
                    .as_deref()
                    .and_then(|f| f.rsplit_once('.'))
                    .map(|(p, _)| p.to_string())
                    .unwrap_or_default();
                let needs = fq.clone().filter(|f| {
                    !imported.contains(&f.as_str())
                        && pkg != t.syms.package
                        && !pkg.is_empty()
                        && !imported
                            .iter()
                            .any(|i| i.ends_with(".*") && pkg == i.trim_end_matches(".*"))
                });
                items.push(Item {
                    label: h.name.clone(),
                    detail: h.detail,
                    insert: h.name,
                    import: needs,
                    template: None,
                });
            }
            // library classes and top-level functions (Text, Column, ViewModel…), with their import
            let have: std::collections::HashSet<String> =
                items.iter().map(|i| i.label.clone()).collect();
            for (_, name) in index::rank_names(prefix, self.libs.names(), 20) {
                let Some(sym) = self.libs.named(name).next() else {
                    continue;
                };
                if have.contains(name) {
                    continue;
                }
                let fq = sym.qualified();
                let needs = (!imported.contains(&fq.as_str())
                    && *sym.package != *t.syms.package
                    && !imported
                        .iter()
                        .any(|i| i.ends_with(".*") && &*sym.package == i.trim_end_matches(".*")))
                .then_some(fq);
                items.push(Item {
                    label: name.to_string(),
                    detail: libs_ui::lib_hit(sym, 0).detail,
                    insert: name.to_string(),
                    import: needs,
                    template: None,
                });
            }
            for k in crate::lexer::KEYWORDS
                .iter()
                .filter(|k| k.starts_with(prefix) && **k != prefix)
            {
                items.push(Item {
                    label: k.to_string(),
                    detail: "keyword".into(),
                    insert: k.to_string(),
                    import: None,
                    template: None,
                });
            }
            // live templates: an exact name goes first, so Tab expands it
            if t.path.extension().is_some_and(|e| e == "kt") {
                for tpl in crate::android_kit::TEMPLATES
                    .iter()
                    .filter(|x| x.abbr.starts_with(prefix))
                {
                    let item = Item {
                        label: tpl.abbr.to_string(),
                        detail: format!("template · {}", tpl.about),
                        insert: tpl.abbr.to_string(),
                        import: None,
                        template: Some(tpl),
                    };
                    if tpl.abbr == prefix {
                        items.insert(0, item);
                    } else {
                        items.push(item);
                    }
                }
            }
        }
        let typed = prefix.to_string();
        let asked = self.ask_completion(start);
        if items.is_empty() && self.lsp.is_none() {
            self.completion = None;
            return;
        }
        self.completion = Some(Completion {
            path: self.tabs[self.active].path.clone(),
            start,
            own: items.clone(),
            typed,
            items,
            selected: 0,
            asked,
        });
    }

    /// The open completion still belongs to the word at the cursor in the active tab (the
    /// cursor can move away from it, or another tab can be in front).
    fn completion_here(&self) -> bool {
        let (Some(c), Some(t)) = (&self.completion, self.tabs.get(self.active)) else {
            return false;
        };
        // and the word is still the one it was listed for: an edit that is no typing (a line
        // command, a reload) can put another word at the same offsets
        t.path == c.path
            && t.cursor >= c.start
            && word_bounds(&t.text, t.cursor).0 == c.start
            && t.text.get(c.start..t.cursor) == Some(c.typed.as_str())
    }

    /// Asks kotlin-lsp for completions at the cursor; false while it is starting or behind
    /// (`poll` asks again then). The server needs the typed text, but analysis, the index and
    /// colouring wait for the typing pause (`settle`): per keystroke they made typing slow.
    fn ask_completion(&mut self, start: usize) -> bool {
        let t = &self.tabs[self.active];
        let Some(l) = self.lsp.as_mut().filter(|l| l.ready && !l.busy()) else {
            return false;
        };
        if t.dirty_since.is_some() {
            l.did_change(&t.path, &t.text);
        }
        let (line, col) = lsp::position(&t.text, t.cursor);
        l.completion(&t.path, line, col, start, t.cursor);
        true
    }

    fn accept_completion(&mut self) {
        if self.refuse_during_checkout() {
            self.completion = None;
            return;
        }
        self.nav += 1; // the user's edit
        self.settle(true);
        let Some(c) = self.completion.take() else {
            return;
        };
        let Some(item) = c.items.get(c.selected).cloned() else {
            return;
        };
        if self.active_editor_readonly() {
            return;
        }
        let t = &mut self.tabs[self.active];
        let end = word_bounds(&t.text, t.cursor).1.max(t.cursor);
        if let Some(tpl) = item.template {
            self.expand_template(c.start, end, tpl);
            return;
        }
        t.text.replace_range(c.start..end, &item.insert);
        let mut cursor = c.start + item.insert.len();
        if let Some(fq) = item.import {
            let at = import_position(&t.text);
            let line = format!("import {fq}\n");
            t.text.insert_str(at, &line);
            if at <= cursor {
                cursor += line.len();
            }
        }
        t.goto = Some(cursor);
        t.reanalyse();
        let path = t.path.clone();
        self.index
            .put(path.clone(), self.tabs[self.active].syms.clone());
        if let Some(l) = self.lsp.as_mut() {
            l.did_change(&path, &self.tabs[self.active].text);
        }
    }

    /// The usages the dropdown lists: every found line except the declaration itself.
    fn popup_usages(&self) -> Vec<&FoundLine> {
        let Some(p) = &self.usages_popup else {
            return Vec::new();
        };
        usage_filter::apply(&self.settings, &self.root(), &self.found)
            .into_iter()
            .map(|i| &self.found[i])
            .filter(|f| (&f.path, f.offset) != (&p.decl.0, p.decl.1))
            .collect()
    }

    fn root(&self) -> PathBuf {
        self.project
            .as_ref()
            .map(|p| p.root.clone())
            .unwrap_or_default()
    }

    /// ↑ ↓ Enter Esc for the usages dropdown, taken before the editor sees them.
    fn usages_popup_keys(&mut self, ctx: &egui::Context) {
        if self.usages_popup.is_none() {
            return;
        }
        let key = |k| ctx.input_mut(|i| i.consume_key(Modifiers::NONE, k));
        let (esc, down, up, enter) = (
            key(Key::Escape),
            key(Key::ArrowDown),
            key(Key::ArrowUp),
            key(Key::Enter),
        );
        let n = self.popup_usages().len();
        let chosen = enter
            .then(|| self.usages_popup.as_ref().map(|p| p.selected))
            .flatten()
            .and_then(|i| {
                self.popup_usages()
                    .get(i)
                    .map(|f| (f.path.clone(), f.offset))
            });
        if let Some(p) = self.usages_popup.as_mut() {
            if down {
                p.selected = (p.selected + 1).min(n.saturating_sub(1));
            }
            if up {
                p.selected = p.selected.saturating_sub(1);
            }
        }
        if esc || chosen.is_some() {
            self.usages_popup = None;
        }
        if let Some((f, o)) = chosen {
            self.open_file(&f, Some(o));
        }
    }

    /// Android Studio's "Show usages" dropdown: one row per usage (file:line and the code),
    /// at the caret. One usage jumps straight to it.
    fn usages_popup_ui(&mut self, ctx: &egui::Context) {
        let Some(p) = &self.usages_popup else { return };
        let (word, pos, selected, settled) = (p.word.clone(), p.pos, p.selected, p.settled);
        let searching = self.find_rx.is_some();
        let list: Vec<FoundLine> = self.popup_usages().into_iter().cloned().collect();
        let all = self
            .found
            .iter()
            .filter(|f| (&f.path, f.offset) != (&p.decl.0, p.decl.1))
            .count();
        if !searching && !settled && list.len() == 1 {
            let (f, o) = (list[0].path.clone(), list[0].offset);
            self.usages_popup = None;
            self.open_file(&f, Some(o));
            return;
        }
        let (mut chosen, mut to_panel) = (None, false);
        let title = if searching {
            format!("Usages of `{word}`  searching…")
        } else {
            let mut files: Vec<&Path> = list.iter().map(|f| f.path.as_path()).collect();
            files.dedup();
            format!(
                "Usages of `{word}`  {} in {} files",
                list.len(),
                files.len()
            )
        };
        let area = egui::Area::new(egui::Id::unique("usages_popup"))
            .fixed_pos(pos)
            .order(egui::Order::Foreground)
            .constrain(true)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_width(640.0);
                    ui.label(RichText::new(title).strong());
                    usage_filter::bar(ui, &mut self.settings, all - list.len());
                    ui.separator();
                    if !searching && list.is_empty() {
                        let why = if all > 0 {
                            "All usages are hidden by the filters"
                        } else {
                            "No usages found"
                        };
                        ui.label(RichText::new(why).color(theme::t().weak));
                    }
                    egui::ScrollArea::vertical()
                        .max_height(320.0)
                        .show(ui, |ui| {
                            for (i, f) in list.iter().enumerate() {
                                let (icon, tint) = file_icon(&f.path);
                                let name = f
                                    .path
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_default();
                                let mut job = egui::text::LayoutJob::default();
                                let fmt = |color, size| egui::TextFormat {
                                    font_id: FontId::monospace(size),
                                    color,
                                    ..Default::default()
                                };
                                job.append(icon, 0.0, fmt(tint, 12.0));
                                job.append(
                                    &format!(" {name}:{}  ", f.line),
                                    0.0,
                                    fmt(theme::t().weak, 12.0),
                                );
                                job.append(f.text.trim(), 0.0, fmt(theme::t().text, 12.5));
                                let r = ui.selectable_label(i == selected, job);
                                if i == selected {
                                    r.scroll_to_me(None);
                                }
                                if r.clicked() {
                                    chosen = Some((f.path.clone(), f.offset));
                                }
                            }
                        });
                    ui.separator();
                    let more = format!(
                        "Open in Find panel  {}",
                        keymap::text(self.keymap, Action::References)
                    );
                    if ui.link(RichText::new(more).small()).clicked() {
                        to_panel = true;
                    }
                });
            });
        if let Some(p) = self.usages_popup.as_mut() {
            p.settled |= !searching;
            p.selected = p.selected.min(list.len().saturating_sub(1));
        }
        let opened_now = self
            .usages_popup
            .as_ref()
            .is_some_and(|p| p.frame == self.frames);
        let clicked_away = !opened_now && area.response.clicked_elsewhere();
        if chosen.is_some() || to_panel || clicked_away {
            self.usages_popup = None;
        }
        if to_panel {
            self.open_bottom(Bottom::Find);
        }
        if let Some((f, o)) = chosen {
            self.open_file(&f, Some(o));
        }
    }

    fn completion_popup(&mut self, ui: &mut Ui, pos: Option<egui::Pos2>, editor: egui::Id) {
        if !self.completion_here() {
            self.completion = None;
            return;
        }
        let Some(c) = &self.completion else { return };
        if c.items.is_empty() {
            // nothing shown yet: it ends when the editor loses focus, like a shown one
            if !ui.memory(|m| m.has_focus(editor)) {
                self.completion = None;
            }
            return;
        }
        let Some(pos) = pos else { return };
        let mut pick = None;
        let shown = egui::Area::new(egui::Id::unique("completion"))
            .fixed_pos(pos)
            .order(egui::Order::Foreground)
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_max_width(520.0);
                    egui::ScrollArea::vertical()
                        .max_height(260.0)
                        .show(ui, |ui| {
                            for (i, it) in c.items.iter().enumerate() {
                                ui.horizontal(|ui| {
                                    let r = ui.selectable_label(
                                        i == c.selected,
                                        RichText::new(&it.label).monospace(),
                                    );
                                    if i == c.selected {
                                        r.scroll_to_me(None);
                                    }
                                    let mut d = it.detail.clone();
                                    if it.import.is_some() {
                                        d.push_str("  (+import)");
                                    }
                                    // the whole row picks, not only the name
                                    let detail = ui.add(
                                        egui::Label::new(RichText::new(d).weak().small())
                                            .selectable(false)
                                            .sense(egui::Sense::click()),
                                    );
                                    if r.clicked() || detail.clicked() {
                                        pick = Some(i);
                                    }
                                });
                            }
                        });
                });
            });
        if pick.is_none() && !ui.memory(|m| m.has_focus(editor)) {
            let over = ui
                .input(|i| i.pointer.hover_pos())
                .is_some_and(|p| shown.response.rect.contains(p));
            if over && ui.input(|i| i.pointer.any_click()) {
                // a click on the popup's edge or scroll bar: typing goes on in the editor
                ui.memory_mut(|m| m.request_focus(editor));
            } else {
                // focus went elsewhere (a click outside, ⌘F, another panel): close it, as before
                self.completion = None;
                return;
            }
        }
        if let Some(i) = pick {
            if let Some(c) = self.completion.as_mut() {
                c.selected = i;
            }
            self.accept_completion();
        }
    }

    // ---------- Compose panel ----------

    fn compose_panel(&mut self, ui: &mut Ui) {
        let Some(tab) = self.tabs.get(self.active) else {
            ui.label("Open a Kotlin file to see its composables.");
            return;
        };
        let composables: Vec<&Decl> = tab
            .syms
            .decls
            .iter()
            .filter(|d| d.is_composable())
            .collect();
        if composables.is_empty() {
            ui.label("No @Composable functions in this file.");
            return;
        }
        // the composable under the cursor, unless one was picked in the list
        let at_cursor = composables
            .iter()
            .find(|d| d.body.as_ref().is_some_and(|b| b.contains(&tab.cursor)))
            .map(|d| d.name.clone());
        let current = at_cursor
            .or(self.selected_composable.clone())
            .filter(|n| composables.iter().any(|d| &d.name == n))
            .unwrap_or_else(|| composables[0].name.clone());
        let mut jump: Option<usize> = None;
        let mut pick = None;
        let mut render = false;
        let mut zoom: Option<usize> = None;
        let mut render_req: Option<crate::preview::Request> = None;
        // only the previews by default; the composables list, UI tree, preview names and Compose
        // checks sit behind "Structure" (remembered per project)
        let mut structure = self.show_structure;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.toggle_value(&mut structure, RichText::new(format!("{}  Structure", ic::TREE_STRUCTURE)).small())
                            .on_hover_text("Show the composables, the UI tree, the preview names and the Compose checks");
                    });
                });
                if structure {
                egui::CollapsingHeader::new(
                    RichText::new(format!("{}  Composables ({})", ic::CUBE, composables.len()))
                        .strong(),
                )
                .default_open(composables.len() <= 8)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("composables")
                        .max_height(220.0)
                        .show(ui, |ui| {
                            let font = egui::TextStyle::Body.resolve(ui.style());
                            for d in &composables {
                                // one font for the list; a preview gets the image icon, and a long name ends
                                // in "…" (full name on hover) instead of breaking mid-word
                                let icon = if d.is_preview() { ic::IMAGE } else { ic::CUBE };
                                let room = ui.available_width() - 34.0;
                                let label = format!("{icon}  {}", theme::elide(ui, &d.name, &font, room));
                                if ui
                                    .selectable_label(d.name == current, label)
                                    .on_hover_text(&d.name)
                                    .clicked()
                                {
                                    pick = Some(d.name.clone());
                                    jump = Some(d.offset);
                                }
                            }
                        });
                });
                }
                let Some(d) = composables.iter().find(|d| d.name == current) else {
                    return;
                };
                let key = (
                    tab.path.clone(),
                    tab.rev,
                    self.index.read().generation,
                    self.outputs_gen,
                    d.name.clone(),
                );
                if self.compose_view.as_ref().is_none_or(|v| v.key != key) {
                    let is_ui = |n: &str| compose::is_ui_call(n, &self.index.read(), &self.libs);
                    self.compose_view = Some(ComposeView {
                        key,
                        tree: compose::tree(&tab.text, d, &is_ui),
                    });
                }
                let Some(view) = &self.compose_view else {
                    return;
                };
                if structure {
                    ui.separator();
                    theme::section(ui, ic::TREE_STRUCTURE, &format!("UI tree · {}", d.name));
                    if view.tree.is_empty() {
                        ui.label(RichText::new("No UI calls found.").weak());
                    }
                    for n in &view.tree {
                        node_ui(ui, n, &mut jump);
                    }
                    ui.separator();
                    theme::section(ui, ic::IMAGE, "Previews");
                }
                let previews: Vec<String> = tab
                    .syms
                    .decls
                    .iter()
                    .filter(|d| d.is_preview())
                    .map(|d| d.name.clone())
                    .collect();
                if previews.is_empty() {
                    ui.label(RichText::new("No @Preview functions in this file.").weak());
                }
                let font = egui::TextStyle::Body.resolve(ui.style());
                for p in previews.iter().filter(|_| structure) {
                    let room = ui.available_width() - 8.0;
                    if ui.link(theme::elide(ui, p, &font, room)).on_hover_text(p).clicked() {
                        jump = tab
                            .syms
                            .decls
                            .iter()
                            .find(|d| &d.name == p)
                            .map(|d| d.offset);
                    }
                }
                render_req = preview_request(tab, self.project.as_ref());
                if render_req.is_some() {
                    render = ui
                        .add_enabled(!self.previews.busy, egui::Button::new(format!("{}  Render again", ic::IMAGE)))
                        .on_hover_text("Previews are drawn by themselves when the file opens or is saved")
                        .clicked();
                }
                if previews.len() > render_req.as_ref().map_or(0, |r| r.previews.len()) {
                    ui.label(RichText::new("Previews inside a class or object are not drawn yet.").weak());
                }
                let mine = self.previews.file.as_deref() == Some(tab.path.as_path());
                if self.previews.busy {
                    // the real step and a thin bar first (always in view), then a loading card per
                    // preview, the size of its last picture (dimmed) or a soft frame
                    loading_step(ui, &self.previews.note, self.previews.progress);
                    for name in &self.previews.pending {
                        ui.add_space(6.0);
                        ui.label(RichText::new(name).strong()).on_hover_text(name);
                        let old = mine
                            .then(|| self.previews.cards.iter().find(|(n, _)| n == name))
                            .flatten()
                            .and_then(|(_, c)| c.as_ref().ok());
                        loading_card(ui, old);
                    }
                } else {
                    if !self.previews.note.is_empty() {
                        ui.label(RichText::new(&self.previews.note).weak());
                    }
                    if mine {
                        for (i, (name, card)) in self.previews.cards.iter().enumerate() {
                            ui.add_space(6.0);
                            ui.label(RichText::new(name).strong()).on_hover_text(name);
                            match card {
                                Ok(tex) => {
                                    // the whole picture, scaled to the panel's width; a click opens it full size
                                    let size = tex.size_vec2();
                                    let w = ui.available_width() - 4.0;
                                    let r = ui
                                        .add(egui::Image::new((tex.id(), egui::vec2(w, size.y * w / size.x))).sense(egui::Sense::click()))
                                        .on_hover_cursor(egui::CursorIcon::ZoomIn)
                                        .on_hover_text("Open full size");
                                    if r.clicked() {
                                        zoom = Some(i);
                                    }
                                }
                                Err(e) => {
                                    ui.label(RichText::new(e).monospace().color(error()));
                                }
                            }
                        }
                    }
                }

                if !structure {
                    return;
                }
                ui.separator();
                theme::section(ui, ic::CHECK_CIRCLE, "Compose checks");
                for l in tab.lints.iter() {
                    let line = tab.text[..l.offset].matches('\n').count() + 1;
                    let c = if l.severity == Severity::Warning {
                        warn()
                    } else {
                        info()
                    };
                    let icon = if c == warn() {
                        ic::WARNING
                    } else {
                        ic::LIGHTNING
                    };
                    if theme::problem_row(ui, icon, c, &l.message, &format!("line {line}"))
                        .on_hover_text(l.rule)
                        .clicked()
                    {
                        jump = Some(l.offset);
                    }
                }
            });
        let path = tab.path.clone();
        if structure != self.show_structure {
            self.show_structure = structure;
            self.save_session(true);
        }
        if let Some(n) = pick {
            self.selected_composable = Some(n);
        }
        if let Some(o) = jump {
            self.open_file(&path, Some(o));
        }
        if zoom.is_some() {
            self.previews.zoom = zoom;
        }
        if let Some(i) = self.previews.zoom
            && let Some((name, Ok(tex))) = self.previews.cards.get(i)
        {
            // full size: the picture at its pixels (half on a Retina screen, as rendered at 2x)
            let mut open = true;
            let size = tex.size_vec2() / 2.0;
            egui::Window::new(name.as_str())
                .id(egui::Id::unique("preview_zoom"))
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_size(size.min(egui::vec2(900.0, 900.0)))
                .show(ui.ctx(), |ui| {
                    egui::ScrollArea::both().show(ui, |ui| ui.image((tex.id(), size)));
                });
            if !open {
                self.previews.zoom = None;
            }
        }
        // during a checkout the status says to wait
        if render
            && !self.refuse_during_checkout()
            && let Some(mut r) = render_req
        {
            if let Some(p) = r.project.as_mut() {
                p.changed = std::mem::take(&mut self.previews.saved);
            }
            let ctx = ui.ctx().clone();
            self.previews.busy = true;
            self.previews.progress = None;
            self.previews.pending = r.previews.clone();
            self.previews.note = "Waiting for the preview worker".into();
            self.previews.client.get_or_insert_with(|| crate::preview::Client::new(&ctx)).request(r);
        }
    }

    /// Preview worker messages: status lines, pictures (decoded off the UI thread; only the texture
    /// upload happens here) and error texts for the cards.
    fn poll_previews(&mut self, ctx: &egui::Context) {
        // by itself: a file with previews that was just opened or saved (no unsaved edits) is drawn
        if let Some(tab) = self.tabs.get(self.active)
            && !self.checkout_busy() // the files may change under the worker
            && tab.text == tab.saved
            && let Some(mut r) = preview_request(tab, self.project.as_ref())
        {
            let key = (tab.path.clone(), hash(&tab.saved));
            if self.previews.sent.as_ref() != Some(&key) {
                if let Some(p) = r.project.as_mut() {
                    p.changed = std::mem::take(&mut self.previews.saved);
                }
                self.previews.sent = Some(key);
                self.previews.busy = true;
                self.previews.progress = None;
                self.previews.pending = r.previews.clone();
                self.previews.note = "Waiting for the preview worker".into();
                self.previews.client.get_or_insert_with(|| crate::preview::Client::new(ctx)).request(r);
            }
        }
        let p = &mut self.previews;
        while let Some(e) = p.client.as_ref().and_then(crate::preview::Client::poll) {
            match e {
                crate::preview::Event::Status(_, s, progress) => {
                    p.busy = !s.starts_with("Skipped");
                    p.note = s;
                    p.progress = progress;
                }
                // a request this window replaced: the newer one answers
                crate::preview::Event::Skipped { .. } => {}
                crate::preview::Event::Failed { file, error, .. } => {
                    p.busy = false;
                    p.note = String::new();
                    p.cards = vec![("Could not draw the previews".into(), Err(error))];
                    p.file = Some(file);
                }
                crate::preview::Event::Done { file, cards, .. } => {
                    p.busy = false;
                    p.note = String::new();
                    p.cards = cards
                        .into_iter()
                        .map(|(name, pic)| {
                            let tex = pic
                                .and_then(|p| p.image.ok_or_else(|| "no pixels".to_string()))
                                .map(|img| ctx.load_texture(format!("preview:{name}"), img, Default::default()));
                            (name, tex)
                        })
                        .collect();
                    p.file = Some(file);
                }
            }
        }
    }

    fn bottom_panel(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let problems = self.problem_count();
            let labels = [
                (
                    Bottom::Problems,
                    format!("{}  Problems  {problems}", ic::WARNING),
                ),
                (
                    Bottom::Build,
                    if self.gradle.is_some() {
                        format!("{}  Building…", ic::CLOCK_COUNTER_CLOCKWISE)
                    } else {
                        format!("{}  Build", ic::STACK)
                    },
                ),
                (
                    Bottom::Find,
                    format!("{}  Find  {}", ic::MAGNIFYING_GLASS, self.found.len()),
                ),
                (Bottom::Logcat, format!("{}  Logcat", ic::TERMINAL)),
                (
                    Bottom::Tests,
                    if self.tests.running() {
                        format!("{}  Testing…", ic::CLOCK_COUNTER_CLOCKWISE)
                    } else {
                        format!("{}  Tests", ic::CHECK_CIRCLE)
                    },
                ),
                (Bottom::Performance, format!("{}  Performance", ic::GAUGE)),
            ];
            let mut tabs = theme::Tabs::new(ui, "bottom");
            for (b, label) in labels {
                if tabs.tab(ui, self.bottom == b, label).clicked() {
                    self.bottom = b;
                }
            }
            tabs.finish(ui);
        });
        // the old toolbar's Gradle task, on its own row in the Build tab (beside the tabs it would
        // be cut off in a narrow window); the device captures are in Logcat's own row
        if self.bottom == Bottom::Build {
            ui.horizontal_wrapped(|ui| {
                self.build_controls(ui);
                if ui.small_button("Reload stability").clicked()
                    && let Some(p) = self.project.take()
                {
                    self.reload_stability(&p, &ui.ctx().clone());
                    self.project = Some(p);
                }
            });
        }
        ui.separator();
        let mut open: Option<(PathBuf, usize)> = None;
        // `show_rows` adds the item spacing itself; every row is drawn exactly this high
        let row_h = ui.text_style_height(&egui::TextStyle::Monospace);
        match self.bottom {
            Bottom::Problems => {
                // the editor's keys (a quick fix) may have edited after the frame-start pass
                if let Some(t) = self.tabs.get_mut(self.active) {
                    t.follow_edits();
                }
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // compile errors from the last build, every file
                        let root = self
                            .project
                            .as_ref()
                            .map(|p| p.root.clone())
                            .unwrap_or_default();
                        let mut files: Vec<&PathBuf> = self.build_problems.keys().collect();
                        files.sort();
                        for f in files {
                            let rel = f.strip_prefix(&root).unwrap_or(f).display().to_string();
                            for (l, c, sev, msg) in &self.build_problems[f] {
                                let (icon, tint) = if *sev == 1 {
                                    (ic::X, error())
                                } else {
                                    (ic::WARNING, warn())
                                };
                                let r = theme::problem_row(
                                    ui,
                                    icon,
                                    tint,
                                    msg,
                                    &format!("{rel}:{l}:{c}"),
                                );
                                if r.clicked()
                                    && let Ok(text) = std::fs::read_to_string(f)
                                {
                                    open = Some((
                                        f.clone(),
                                        lsp::offset(
                                            &text,
                                            l.saturating_sub(1),
                                            c.saturating_sub(1),
                                        ),
                                    ));
                                }
                            }
                        }
                        let Some(t) = self.tabs.get(self.active) else {
                            return;
                        };
                        // bytes: an offset may sit inside a character until its next move
                        let line_of = |o: usize| {
                            t.text.as_bytes()[..o.min(t.text.len())].iter().filter(|&&b| b == b'\n').count() + 1
                        };
                        let rows = t
                            .diagnostics
                            .iter()
                            .map(|(r, s, m)| {
                                (
                                    r.start,
                                    if *s == 1 {
                                        (ic::X, error())
                                    } else {
                                        (ic::WARNING, warn())
                                    },
                                    String::new(),
                                    m.clone(),
                                )
                            })
                            .chain(t.lints.iter().map(|l| {
                                (
                                    l.offset,
                                    if l.severity == Severity::Warning {
                                        (ic::WARNING, warn())
                                    } else {
                                        (ic::LIGHTNING, info())
                                    },
                                    l.rule.to_string(),
                                    l.message.clone(),
                                )
                            }));
                        if t.diagnostics.is_empty()
                            && t.lints.is_empty()
                            && self.build_problems.is_empty()
                        {
                            crate::theme::centred(ui, |ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "{}  No problems in this file",
                                        ic::CHECK_CIRCLE
                                    ))
                                    .color(crate::theme::t().weak),
                                )
                            });
                        }
                        for (o, (icon, color), rule, msg) in rows {
                            let detail = if rule.is_empty() {
                                format!("line {}", line_of(o))
                            } else {
                                format!("{rule} · line {}", line_of(o))
                            };
                            if theme::problem_row(ui, icon, color, &msg, &detail).clicked() {
                                open = Some((t.path.clone(), o));
                            }
                        }
                    });
            }
            Bottom::Build => {
                // only visible rows are laid out, so a 20 000-line log stays fast
                egui::ScrollArea::both()
                    .auto_shrink([false, false])
                    .stick_to_bottom(true)
                    .show_rows(ui, row_h, self.console.len(), |ui, range| {
                        for line in &self.console[range] {
                            fixed_row(ui, row_h, |ui| match compiler_location(line) {
                                Some((p, l, c)) => {
                                    let color = if line.starts_with("e:") { error() } else { warn() };
                                    if ui
                                        .link(RichText::new(line).monospace().color(color))
                                        .clicked()
                                        && let Ok(text) = std::fs::read_to_string(&p)
                                    {
                                        open = Some((
                                            p,
                                            lsp::offset(
                                                &text,
                                                l.saturating_sub(1),
                                                c.saturating_sub(1),
                                            ),
                                        ));
                                    }
                                }
                                None => {
                                    ui.label(
                                        RichText::new(line)
                                            .monospace()
                                            .color(crate::theme::t().code),
                                    );
                                }
                            });
                        }
                    });
            }
            Bottom::Logcat => self.logcat_panel(ui),
            Bottom::Tests => self.tests_panel(ui),
            // the panel keeps its height now: the graph and the list scroll instead of growing it
            Bottom::Performance => {
                egui::ScrollArea::vertical()
                    .id_salt("perf_scroll")
                    .min_scrolled_height(0.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.perf_panel(ui));
            }
            Bottom::Find => {
                let root = self
                    .project
                    .as_ref()
                    .map(|p| p.root.clone())
                    .unwrap_or_default();
                self.find_shown
                    .update(&self.settings, &root, &self.found, self.found_gen);
                let shown = &self.find_shown;
                if !self.found_title.is_empty() {
                    let busy = if self.find_rx.is_some() {
                        "  searching…"
                    } else {
                        ""
                    };
                    let title = format!(
                        "{}: {} in {} files{busy}",
                        self.found_title,
                        shown.lines.len(),
                        shown.files
                    );
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(title).strong());
                        ui.separator();
                        usage_filter::bar(
                            ui,
                            &mut self.settings,
                            self.found.len() - shown.lines.len(),
                        );
                    });
                }
                let rows = &shown.rows;
                egui::ScrollArea::both()
                    .auto_shrink([false, false])
                    .show_rows(ui, row_h, rows.len(), |ui, range| {
                        for row in &rows[range] {
                            let i = match row {
                                usage_filter::Row::Line(i) => *i,
                                usage_filter::Row::Group(title, n) => {
                                    fixed_row(ui, row_h, |ui| {
                                        ui.label(
                                            RichText::new(format!("{title} ({n})"))
                                                .strong()
                                                .color(crate::theme::t().weak),
                                        )
                                    });
                                    continue;
                                }
                            };
                            let f = &self.found[i];
                            let rel = f
                                .path
                                .strip_prefix(&root)
                                .unwrap_or(&f.path)
                                .display()
                                .to_string();
                            let r = fixed_row(ui, row_h, |ui| {
                                let r = ui.link(
                                    RichText::new(&f.text)
                                        .monospace()
                                        .color(crate::theme::t().text),
                                );
                                ui.label(
                                    RichText::new(format!("{rel}:{}", f.line))
                                        .color(crate::theme::t().weak)
                                        .small(),
                                );
                                r
                            });
                            if r.clicked() {
                                open = Some((f.path.clone(), f.offset));
                            }
                        }
                    });
            }
        }
        if let Some((p, o)) = open {
            self.open_file(&p, Some(o));
        }
    }
}

impl eframe::App for App {
    fn on_exit(&mut self) {
        // a checkout still switching files stops first (it would go on after the window)
        let stopped = self.stop_checkouts();
        for n in &stopped {
            eprintln!("droid-lite: Check out of #{n} was stopped");
        }
        self.save_session(true);
        // after a stopped checkout the tree may be half switched: nothing is written over it
        if self.settings.autosave && stopped.is_empty() {
            self.autosave();
        }
        // a save stuck on a slow disk does not hold the quit: its tab is still unsaved below
        let wait = if self.quit_now {
            std::time::Duration::ZERO
        } else {
            SAVE_WAIT_ON_QUIT
        };
        if !saver::wait_for(wait) {
            eprintln!("droid-lite: a save was still running at quit; its tab's text is kept");
        }
        self.poll_saves();
        // a forced quit never loses typing: what is still unsaved goes to local history, else to
        // the unsaved folder (and the log)
        let failed = self.keep_copies(&self.unsaved_tabs());
        self.backups_kept(&failed);
        // every plugin list, view, run and watch (and tools they left running) is killed now
        // (their Drop), not left to threads that end with the app
        self.tests = Default::default();
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let esc_busy = self.esc_busy(&ctx);
        let mut watch = Watchdog::start();
        watch.stage("background results", || self.poll(&ctx));
        self.poll_saves();
        self.poll_format();
        watch.stage("disk changes", || self.poll_disk(&ctx));
        watch.stage("analysis", || self.settle(false));
        // before anything reads them (the Problems list draws before the editor)
        self.tabs.iter_mut().for_each(Tab::follow_edits);
        watch.stage("git blame", || self.poll_git(&ctx));
        self.poll_diff(&ctx);
        self.finish_land();
        // index changes an edit queued while the worker was reading go in now
        if !self.index.flush() {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(10));
        }
        // a file a failed change took out is read again from disk, on the worker
        if self.index.rescan_due() {
            self.xref.submit("rescan", |s, _| s.rescan());
        } else if let Some(wait) = self.index.repair_wait() {
            ui.ctx().request_repaint_after(wait);
        }
        self.poll_usages();
        self.poll_logcat(&ctx);
        self.poll_launch();
        self.poll_capture(&ctx);
        self.rescan_resources(&ctx);
        self.poll_libs();
        self.poll_fetches();
        if let Some((call, started, rx)) = &self.lib_usages_note
            && let Ok(state) = rx.try_recv()
        {
            let (call, started) = (call.clone(), *started);
            self.lib_usages_note = None;
            match state {
                libsrc_ui::UsagesState::Exact => {}
                libsrc_ui::UsagesState::Downloading(key) => {
                    // its download may have ended already, before this list: search again now
                    if self
                        .fetches
                        .ended
                        .get(&key)
                        .is_some_and(|(_, at)| *at >= started)
                        && let Some(ctx) = self.ctx.clone()
                    {
                        self.search_again(|a| a.search_lib_usages(call, &ctx));
                    } else {
                        if let Some(t) = self.tabs.get(self.active) {
                            self.fetches.usages_again = Some((call.clone(), key, t.path.clone()));
                        }
                        self.status = format!(
                            "References to `{}.{}` are approximate until its source is downloaded",
                            call.class, call.member
                        );
                    }
                }
                libsrc_ui::UsagesState::NotLibrary => {
                    // not a library class after all: the project's declarations of the name
                    if let Some(ctx) = self.ctx.clone() {
                        self.found_title = format!("References to `{}`", call.member);
                        self.search_again(|a| a.search_project(call.member.clone(), true, None, None, &ctx));
                    }
                }
                libsrc_ui::UsagesState::NoSource => {
                    self.status = format!(
                        "References to `{}.{}`: calls on the same class (its source is not available)",
                        call.class, call.member
                    );
                }
            }
        }
        self.poll_prs();
        self.refresh_changes(&ctx); // git status for tree colours, not only the Current changes tab
        self.watch_focus(&ctx);
        self.guard_close(&ctx);
        self.guard_switch(&ctx);
        self.save_session(false);
        self.backup_tick(&ctx);
        watch.stage("shortcuts", || self.shortcuts(&ctx));
        self.usages_popup_keys(&ctx);
        self.fix_popup_keys(&ctx);
        if let Some(dropped) =
            ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()))
            && dropped.is_dir()
        {
            self.open_project(&dropped, &ctx);
        }
        // the rail has the window's full height, also in focus mode (the old toolbar stayed too):
        // App, the device and the rooms are one click away; a room click leaves focus mode
        watch.stage("rail", || {
            egui::Panel::left("rail")
                .exact_size(rail::WIDTH)
                .resizable(false)
                .show_separator_line(false)
                .frame(
                    egui::Frame::NONE
                        .fill(theme::t().rail)
                        .inner_margin(egui::Margin::symmetric(0, 10)),
                )
                .show(ui, |ui| self.rail(ui))
        });
        // focus mode, and the welcome screen before a project opens, show no side panels
        let hidden = self.panels_hidden();
        watch.stage("status bar", || {
            egui::Panel::bottom("status")
                .frame(
                    egui::Frame::side_top_panel(ui.style())
                        .inner_margin(egui::Margin::symmetric(10, 3)),
                )
                .show(ui, |ui| self.status_bar(ui))
        });
        watch.stage("bottom panel", || {
            let mut open = self.show_bottom && !hidden;
            // limits from the window, not from what the panels before left over
            let max = ui.ctx().content_rect().height() * 0.6;
            let r = egui::Panel::bottom("bottom")
                .resizable(true)
                .default_size(self.settings.panels[0])
                .size_range(160.0..=max.max(160.0)) // 160: Logcat's controls and list still fit
                .show_collapsible(ui, &mut open, |ui| theme::pinned(ui, |ui| self.bottom_panel(ui)));
            if !hidden {
                self.show_bottom = open; // dragged closed, or open again
            }
            self.keep_panel_size(&ctx, 0, ui.scope_id().with("bottom"), open, max, r.map(|r| r.response.rect));
        });
        watch.stage("project tree", || {
            let mut open = self.show_project && !hidden;
            let max = ui.ctx().content_rect().width() * 0.4;
            // 240: the Project / Pull requests tabs fit (a wider row would push Check out out of view)
            let r = egui::Panel::left("project")
                .resizable(true)
                .default_size(self.settings.panels[1])
                .size_range(240.0..=max.max(240.0))
                .show_collapsible(ui, &mut open, |ui| theme::pinned(ui, |ui| self.project_panel(ui)));
            if !hidden {
                self.show_project = open;
            }
            self.keep_panel_size(&ctx, 1, ui.scope_id().with("project"), open, max, r.map(|r| r.response.rect));
        });
        watch.stage("compose panel", || {
            let mut open = self.show_right && !hidden;
            let max = ui.ctx().content_rect().width() * 0.4;
            let r = egui::Panel::right("compose")
                .resizable(true)
                .default_size(self.settings.panels[2])
                .size_range(200.0..=max.max(200.0))
                .show_collapsible(ui, &mut open, |ui| theme::pinned(ui, |ui| {
                    ui.horizontal(|ui| {
                        let mut tabs = theme::Tabs::new(ui, "right");
                        for (r, label) in [
                            (Right::Compose, format!("{}  Compose", ic::CUBE)),
                            (
                                Right::Changes,
                                format!("{}  Current changes", ic::GIT_PULL_REQUEST),
                            ),
                        ] {
                            if tabs.tab(ui, self.right == r, label).clicked() {
                                self.right = r;
                            }
                        }
                        tabs.finish(ui);
                    });
                    ui.separator();
                    match self.right {
                        // the whole panel scrolls: preview cards can be taller than the window
                        Right::Compose => {
                            egui::ScrollArea::vertical()
                                .id_salt("compose_panel_scroll")
                                .auto_shrink([false, false])
                                .show(ui, |ui| self.compose_panel(ui));
                        }
                        Right::Changes => {
                            egui::ScrollArea::vertical()
                                .auto_shrink([false, false])
                                .show(ui, |ui| self.git_panel(ui));
                        }
                    }
                }));
            if !hidden {
                self.show_right = open;
            }
            self.keep_panel_size(&ctx, 2, ui.scope_id().with("compose"), open, max, r.map(|r| r.response.rect));
        });
        watch.stage("diff panel", || {
            // docked beside the editor, like Android Studio's diff (it was a floating window)
            if self.has_diff() && !hidden {
                // the editor keeps 360 pt beside it: with the rail and both side panels a 620 pt diff
                // left it about 80 pt
                let room = ui.available_width();
                let max = if room >= 600.0 { room - 360.0 } else { room * 0.5 }; // short: half each
                egui::Panel::right("diff")
                    .resizable(true)
                    .default_size(620.0_f32.min(max))
                    .size_range(max.min(120.0)..=max)
                    .show(ui, |ui| self.diff_panel(ui));
            }
        });
        let editor_frame = egui::Frame::central_panel(ui.style()).fill(theme::t().editor_bg);
        watch.stage("editor", || {
            egui::CentralPanel::default()
                .frame(editor_frame)
                .show(ui, |ui| self.editor(ui))
        });
        watch.stage("popups", || {
            self.search_window(&ctx);
            self.usages_popup_ui(&ctx);
            self.fix_popup_ui(&ctx);
            self.new_file_ui(&ctx);
            self.translations_window(&ctx);
            self.deep_link_window(&ctx);
            self.refactor_window(&ctx);
            self.shortcuts_window(&ctx);
            self.settings_window(&ctx);
            self.capture_window(&ctx);
            self.history_window(&ctx);
            self.toasts_ui(&ctx);
        });
        self.esc_closes_pane(&ctx, esc_busy);
        self.frames += 1;
        let (total, stages, report) = watch.finish(self.frames);
        if self.frames > 3 {
            // the first frames load fonts and lay out everything once
            self.perf.record(stages, total);
        }
        if let Some(report) = report {
            eprintln!("droid-lite: {report}");
            self.slow = Some((report, Instant::now()));
        }
        if let Some((path, frames)) = self.shot.as_mut().filter(|_| self.indexing.is_none()) {
            *frames += 1;
            let wait: u32 = std::env::var("DROID_LITE_SHOT_FRAMES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(30);
            if *frames == wait {
                let path = path.clone();
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                    egui::ScreenshotCallback::new(move |img| {
                        let buf = image::RgbaImage::from_raw(
                            img.size[0] as u32,
                            img.size[1] as u32,
                            img.as_raw().to_vec(),
                        );
                        if let Some(b) = buf {
                            let _ = b.save(&path);
                        }
                        std::process::exit(0);
                    }),
                ));
            }
            ctx.request_repaint();
        }
    }
}

// ---------- helpers ----------

/// Indent guides and the sticky scope header, both read from indentation, so they work for Kotlin,
/// Java, Gradle scripts and XML alike. Only the lines down to the bottom of the view are looked at.
struct ScopeView<'a> {
    text: &'a str,
    /// Rows can sit lower than `line × row_h` (link rows above declarations), so positions come
    /// from the laid-out rows.
    galley: &'a egui::Galley,
    galley_pos: egui::Pos2,
    gutter: egui::Rect,
    row_h: f32,
    char_w: f32,
    font: &'a FontId,
}

impl ScopeView<'_> {
    /// Paints both; returns the offset of a sticky line that was clicked, and the bottom of the
    /// sticky header (the clip's top when there is none).
    fn paint(&self, ui: &Ui) -> (Option<usize>, f32) {
        let clip = ui.clip_rect();
        let row_top = |i: usize| {
            self.galley_pos.y + self.galley.rows.get(i).map_or(f32::INFINITY, |r| r.pos.y)
        };
        let row = |y: f32| {
            self.galley
                .rows
                .partition_point(|r| self.galley_pos.y + r.pos.y + self.row_h <= y)
        };
        let (top, bottom) = (row(clip.top()), row(clip.bottom()) + 1);
        let lines: Vec<&str> = self.text.split('\n').take(bottom + 1).collect();
        let t = theme::t();
        let p = ui.painter();
        // guides: one thin line per indent level, through blank lines inside a block
        let guide = t.raised;
        for i in top..bottom.min(lines.len()) {
            let y = row_top(i);
            for level in 1..indent_level(&lines, i) {
                let x = self.galley_pos.x + ((level - 1) * INDENT) as f32 * self.char_w;
                p.vline(
                    x.round() + 0.5,
                    y..=y + self.row_h,
                    egui::Stroke::new(1.0, guide),
                );
            }
        }
        // sticky header: the lines that open the scopes around the top line, outermost first
        let mut heads = scope_heads(&lines, top);
        heads.retain(|h| *h < top);
        let heads = &heads[heads.len().saturating_sub(3)..];
        if heads.is_empty() {
            return (None, clip.top());
        }
        let area = egui::Rect::from_min_size(
            egui::pos2(self.gutter.left(), clip.top()),
            egui::vec2(
                clip.right() - self.gutter.left(),
                heads.len() as f32 * self.row_h + 2.0,
            ),
        );
        p.rect_filled(area, 0.0, t.editor_bg);
        p.hline(
            area.x_range(),
            area.bottom(),
            egui::Stroke::new(1.0, t.raised),
        );
        let mut clicked = None;
        for (i, &h) in heads.iter().enumerate() {
            let y = clip.top() + i as f32 * self.row_h;
            let r = egui::Rect::from_min_size(
                egui::pos2(area.left(), y),
                egui::vec2(area.width(), self.row_h),
            );
            let resp = ui.interact(r, ui.scope_id().with(("sticky", i)), egui::Sense::click());
            if resp.hovered() {
                p.rect_filled(r, 0.0, t.current_line);
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            p.text(
                egui::pos2(self.gutter.right() - 12.0, y),
                Align2::RIGHT_TOP,
                (h + 1).to_string(),
                self.font.clone(),
                t.gutter,
            );
            p.text(
                egui::pos2(self.galley_pos.x, y),
                Align2::LEFT_TOP,
                lines[h],
                self.font.clone(),
                t.code,
            );
            if resp.clicked() {
                clicked = Some(lines[..h].iter().map(|l| l.len() + 1).sum::<usize>());
            }
        }
        (clicked, area.bottom())
    }
}

const INDENT: usize = 4;

/// Leading spaces of a line (a tab counts as one indent), or None when the line is blank.
fn indent_of(line: &str) -> Option<usize> {
    let mut n = 0;
    for c in line.chars() {
        match c {
            ' ' => n += 1,
            '\t' => n += INDENT,
            _ => return Some(n),
        }
    }
    None
}

/// How many guides line `i` shows: its indent levels, plus one for the guide at column 0.
/// A blank line takes the smaller indent of the lines around it, so guides run through gaps.
fn indent_level(lines: &[&str], i: usize) -> usize {
    let near = |it: &mut dyn Iterator<Item = &&str>| it.take(200).find_map(|l| indent_of(l));
    let n = indent_of(lines[i]).unwrap_or_else(|| {
        let up = near(&mut lines[..i].iter().rev()).unwrap_or(0);
        let down = near(&mut lines[i + 1..].iter()).unwrap_or(0);
        up.min(down)
    });
    n / INDENT + 1
}

/// The lines that open the scopes around line `at`: walking up, each non-blank line with a smaller
/// indent than the last one found, skipping closers, comments and annotations. Outermost first.
fn scope_heads(lines: &[&str], at: usize) -> Vec<usize> {
    // a blank line belongs to the deeper of its neighbours (the inside of the block it splits)
    let near = |it: &mut dyn Iterator<Item = &&str>| it.take(200).find_map(|l| indent_of(l));
    let at = at.min(lines.len().saturating_sub(1));
    let mut want = indent_of(lines.get(at).unwrap_or(&"")).unwrap_or_else(|| {
        let up = near(&mut lines[..at].iter().rev()).unwrap_or(0);
        let down = near(&mut lines[at + 1..].iter()).unwrap_or(0);
        up.max(down)
    });
    let mut heads = Vec::new();
    for i in (0..at).rev() {
        if want == 0 {
            break;
        }
        let Some(n) = indent_of(lines[i]) else {
            continue;
        };
        let code = lines[i].trim_start();
        let closer = code.starts_with("</") || code.starts_with(['}', ')', ']', '/', '*', '@']);
        if n < want && !closer {
            heads.push(i);
            want = n;
        }
    }
    heads.reverse();
    heads
}


/// Paints the numbers of the visible rows only, right-aligned; the cursor's line is brighter.
fn paint_line_numbers(
    ui: &Ui,
    galley: &egui::Galley,
    galley_pos: egui::Pos2,
    gutter: egui::Rect,
    current: usize,
    font: &FontId,
    theme: &crate::theme::Theme,
) {
    let clip = ui.clip_rect();
    let painter = ui.painter();
    for (i, row) in galley.rows.iter().enumerate() {
        let y = galley_pos.y + row.pos.y;
        if y > clip.bottom() {
            break;
        }
        if y + row.rect().height() < clip.top() {
            continue;
        }
        let color = if i == current {
            theme.text
        } else {
            theme.gutter
        };
        painter.text(
            egui::pos2(gutter.right() - 12.0, y),
            Align2::RIGHT_TOP,
            (i + 1).to_string(),
            font.clone(),
            color,
        );
    }
}

fn hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn byte_of_char(s: &str, ci: usize) -> usize {
    s.char_indices().nth(ci).map_or(s.len(), |(b, _)| b)
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Byte range of the identifier around `at`.
pub fn word_bounds(s: &str, at: usize) -> (usize, usize) {
    let at = at.min(s.len());
    let a = s[..at]
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_word(*c))
        .last()
        .map_or(at, |(i, _)| i);
    let b = s[at..]
        .char_indices()
        .find(|(_, c)| !is_word(*c))
        .map_or(s.len(), |(i, _)| at + i);
    (a, b)
}

/// Where a new import line goes: after the last import, else after the package line, else the top.
fn import_position(s: &str) -> usize {
    let mut at = 0;
    let mut pos = 0;
    for line in s.split_inclusive('\n') {
        let t = line.trim_start();
        if t.starts_with("import ") || (at == 0 && t.starts_with("package ")) {
            at = pos + line.len();
            if t.starts_with("package ") && !s[at..].starts_with("import") {
                // keep one blank line after the package
                if s[at..].starts_with('\n') {
                    at += 1;
                }
            }
        }
        pos += line.len();
    }
    at
}

/// `e: file:///path/File.kt:12:5 message` from the Kotlin compiler.
/// A Kotlin compiler line: `e: file:///path/File.kt:12:5 message` → (path, line, column, severity, message).
fn compiler_problem(line: &str) -> Option<(PathBuf, u32, u32, u8, String)> {
    let (p, l, c) = compiler_location(line)?;
    let msg = line
        .split_once(&format!(":{l}:{c} "))
        .map_or("", |(_, m)| m)
        .trim()
        .to_string();
    Some((p, l, c, if line.starts_with("e:") { 1 } else { 2 }, msg))
}

fn compiler_location(line: &str) -> Option<(PathBuf, u32, u32)> {
    if !(line.starts_with("e:") || line.starts_with("w:")) {
        return None;
    }
    let rest = line.split("file://").nth(1)?;
    let mut parts = rest.splitn(4, ':');
    let p = parts.next()?;
    let l = parts.next()?.trim().parse().ok()?;
    let c = parts.next()?.split_whitespace().next()?.parse().ok()?;
    Some((PathBuf::from(p), l, c))
}

fn texture(
    ctx: &egui::Context,
    cache: &mut HashMap<PathBuf, (SystemTime, egui::TextureHandle)>,
    path: &Path,
) -> Option<egui::TextureHandle> {
    let mtime = path.metadata().and_then(|m| m.modified()).ok()?;
    if let Some((t, h)) = cache.get(path)
        && *t == mtime
    {
        return Some(h.clone());
    }
    let img = image::open(path).ok()?.to_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    let color = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
    let h = ctx.load_texture(path.to_string_lossy(), color, Default::default());
    cache.insert(path.to_path_buf(), (mtime, h.clone()));
    Some(h)
}

/// The size a preview picture is shown at (half its pixels, at most the panel's width).
fn shown_size(ui: &Ui, tex: &egui::TextureHandle) -> egui::Vec2 {
    let size = tex.size_vec2();
    let w = ui.available_width().min(size.x / 2.0);
    egui::vec2(w, size.y * w / size.x)
}

/// A loading preview card: the last picture dimmed, or a soft frame, with a slow, faint shimmer
/// sweeping across it. Repaints at most ~30 times a second, only while a card loads; with macOS
/// Reduce motion the card stays still.
fn loading_card(ui: &mut Ui, old: Option<&egui::TextureHandle>) {
    let size = old.map_or_else(|| egui::vec2(ui.available_width().min(240.0), 160.0), |t| shown_size(ui, t));
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let t = theme::t();
    let p = ui.painter_at(rect);
    p.rect_filled(rect, egui::CornerRadius::same(8), t.raised);
    if let Some(tex) = old {
        p.image(tex.id(), rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), egui::Color32::from_white_alpha(70));
    }
    if theme::reduce_motion() {
        return;
    }
    // a soft band, 40% of the width, crossing every 1.6 s
    let now = ui.input(|i| i.time) as f32;
    let band = rect.width() * 0.4;
    let x = rect.left() - band + (now / 1.6).fract() * (rect.width() + band * 2.0);
    let steps = 12;
    for i in 0..steps {
        let f = i as f32 / steps as f32;
        let a = (1.0 - (f * 2.0 - 1.0).abs()) * 22.0; // brightest in the middle
        let x0 = x + f * band;
        let slice = egui::Rect::from_min_max(egui::pos2(x0, rect.top()), egui::pos2(x0 + band / steps as f32 + 0.5, rect.bottom()));
        p.rect_filled(slice.intersect(rect), 0.0, egui::Color32::from_white_alpha(a as u8));
    }
    ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
}

/// One plain line for a language server that ended by itself, with the reason it printed.
fn lsp_exit_line(name: &str, code: Option<i32>, reason: &str) -> String {
    let how = match code {
        Some(c) => format!("stopped (exit {c})"),
        None => "was stopped by a signal".to_string(),
    };
    if reason.is_empty() {
        format!("{name} {how} and gave no reason")
    } else {
        format!("{name} {how}: {reason}")
    }
}

/// The real step under the loading cards, and a thin bar: filling when the count is known, else a
/// short segment moving back and forth (still with Reduce motion).
fn loading_step(ui: &mut Ui, step: &str, progress: Option<(u64, u64)>) {
    ui.add_space(6.0);
    let text = match progress {
        Some((done, total)) if total > 0 => format!("{step} ({done} of {total})"),
        _ => step.to_string(),
    };
    ui.label(RichText::new(&text).weak());
    let fraction = match progress {
        Some((done, total)) if total > 0 => Some(done as f32 / total as f32),
        _ => None,
    };
    thin_bar(ui, ui.available_width().min(240.0), fraction, &text);
}

/// The app's one progress bar, 3 pt high in theme colours: filled to `fraction`, or with none a short
/// segment moving back and forth (still with Reduce motion). A screen reader reads it as a progress
/// indicator named `label`, as egui's ProgressBar.
fn thin_bar(ui: &mut Ui, width: f32, fraction: Option<f32>, label: &str) {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 3.0), egui::Sense::hover());
    response.widget_info(|| {
        let mut info = egui::WidgetInfo::labeled(egui::accesskit::Role::ProgressIndicator, ui.is_enabled(), label);
        info.value = fraction.map(|f| (f.clamp(0.0, 1.0) as f64 * 100.0).floor());
        info
    });
    let t = theme::t();
    let p = ui.painter_at(rect);
    p.rect_filled(rect, egui::CornerRadius::same(2), t.raised);
    let fill = match fraction {
        Some(f) => egui::Rect::from_min_size(rect.min, egui::vec2(rect.width() * f.clamp(0.0, 1.0), rect.height())),
        None if theme::reduce_motion() => egui::Rect::from_min_size(rect.min, egui::vec2(rect.width() * 0.3, rect.height())),
        _ => {
            let now = ui.input(|i| i.time) as f32;
            let w = rect.width() * 0.3;
            let phase = (now / 1.2).fract();
            let x = rect.left() + (1.0 - (phase * 2.0 - 1.0).abs()) * (rect.width() - w);
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
            egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(w, rect.height()))
        }
    };
    p.rect_filled(fill, egui::CornerRadius::same(2), t.info);
}

/// One UI tree row, in the UI font. A leaf leaves the room of the ▸ arrow empty, so it lines up with
/// the names of headers at the same level instead of with their arrows.
fn node_ui(ui: &mut Ui, n: &compose::Node, jump: &mut Option<usize>) {
    let font = egui::TextStyle::Body.resolve(ui.style());
    if n.children.is_empty() {
        ui.horizontal(|ui| {
            ui.spacing_mut().interact_size.y = 0.0; // as tall as a header row, not a button
            ui.add_space(ui.spacing().icon_width + ui.spacing().icon_spacing - ui.spacing().item_spacing.x);
            let room = ui.available_width() - 8.0;
            if ui.link(theme::elide(ui, &n.name, &font, room)).on_hover_text(&n.name).clicked() {
                *jump = Some(n.offset);
            }
        });
    } else {
        let room = ui.available_width() - 30.0;
        let r = egui::CollapsingHeader::new(theme::elide(ui, &n.name, &font, room))
            .id_salt(n.offset)
            .default_open(true)
            .show(ui, |ui| {
                for c in &n.children {
                    node_ui(ui, c, jump);
                }
            });
        if r.header_response.double_clicked() || r.header_response.secondary_clicked() {
            *jump = Some(n.offset);
        }
    }
}

/// For `--bench`: builds the Project tree (Android view, as the app does), returns its top-level rows.
pub fn bench_tree(p: &Project) -> usize {
    tree::build(p, tree::View::Android).len()
}

/// One row of a `show_rows` list, exactly `h` high (plus the spacing `show_rows` adds itself).
/// `show_rows` places rows by that height alone, so a taller row (a link's minimum size) made the
/// list jump while scrolling or dragging. Wider content still widens the list for side scrolling.
fn fixed_row<R>(ui: &mut Ui, h: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    let rect = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(ui.available_width(), h));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(Align::Center)),
    );
    child.spacing_mut().interact_size.y = 0.0;
    let r = add(&mut child);
    let width = child.min_rect().width().max(rect.width());
    ui.allocate_exact_size(egui::vec2(width, h), egui::Sense::hover());
    r
}

/// Icon and tint for a file in the tree and on tabs.
fn file_icon(path: &Path) -> (&'static str, Color32) {
    match path.extension().and_then(|e| e.to_str()) {
        Some("kt") => (ic::FILE_CODE, Color32::from_rgb(0xA9, 0x7B, 0xFF)),
        Some("java") => (ic::FILE_CODE, Color32::from_rgb(0xE7, 0x8A, 0x4E)),
        Some("xml") => (ic::FILE_TEXT, Color32::from_rgb(0x5F, 0xB8, 0x65)),
        Some("kts" | "gradle") => (ic::WRENCH, Color32::from_rgb(0x58, 0x9D, 0xF6)),
        _ => (ic::FILE, crate::theme::t().weak),
    }
}

/// A word in the editor's head that opens a pane: underlined in the text colour while open (B2-3).
fn header_toggle(ui: &mut Ui, on: bool, text: RichText) -> egui::Response {
    let text = if on { text.color(theme::t().text).underline() } else { text.color(theme::t().weak) };
    ui.add(egui::Button::new(text).frame(false))
}

/// One editor tab: file icon, name (● when unsaved), close button, accent line when active.
/// Returns (clicked, close clicked). Middle-click closes too.
fn tab_widget(ui: &mut Ui, t: &Tab, active: bool) -> (bool, bool) {
    let (icon, tint) = assist::kind_icon(&t.path, is_code(&t.path).then_some(&t.syms));
    let name = t
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let fill = if active {
        crate::theme::t().editor_bg
    } else {
        Color32::TRANSPARENT
    };
    let mut close = false;
    let mut close_rect = egui::Rect::NOTHING;
    let inner = egui::Frame::new()
        .fill(fill)
        .corner_radius(egui::CornerRadius {
            nw: 6,
            ne: 6,
            sw: 0,
            se: 0,
        })
        .inner_margin(egui::Margin::symmetric(10, 5))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(RichText::new(icon).color(tint));
                let color = if active {
                    crate::theme::t().text
                } else {
                    crate::theme::t().weak
                };
                ui.label(
                    RichText::new(if t.dirty() {
                        format!("{name} ●")
                    } else {
                        name.clone()
                    })
                    .color(color),
                );
                let x = ui
                    .add(
                        egui::Button::new(
                            RichText::new(ic::X)
                                .size(11.0)
                                .color(crate::theme::t().weak),
                        )
                        .frame(false),
                    )
                    .on_hover_text("Close  ⌘W");
                close = x.clicked();
                close_rect = x.rect;
            });
        });
    let r = inner
        .response
        .interact(egui::Sense::click())
        .on_hover_text(t.path.display().to_string());
    if active {
        let rect = r.rect;
        ui.painter().hline(
            rect.x_range(),
            rect.bottom() - 1.0,
            egui::Stroke::new(2.0, crate::theme::t().accent),
        );
    }
    // the tab's own click area is added after the × and sits on top of it, so a click on the × arrives
    // as a tab click: where the pointer was decides
    let on_x = r.clicked() && r.interact_pointer_pos().is_some_and(|p| close_rect.expand(2.0).contains(p));
    let close = close || on_x;
    (r.clicked() && !close, close || r.middle_clicked())
}

/// This app again, opening `dir`, in its own process group so it outlives this window.
fn window_command(dir: &Path) -> std::io::Result<std::process::Command> {
    let mut c = std::process::Command::new(std::env::current_exe()?);
    c.arg(dir);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut c, 0);
    Ok(c)
}

fn config_file() -> Option<PathBuf> {
    setting_file("last-project")
}

/// Serialises tests that change process-wide state (environment, theme) with the e2e tests.
#[cfg(test)]
pub fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    e2e::SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// Unsaved edits survive a crash, SIGTERM and SIGINT ([`backup`]); for the window, not `serve`.
pub fn install_crash_backup() {
    backup::install_panic_hook();
    #[cfg(unix)]
    backup::install_signal_handler();
}

/// Writes `bytes` to `path` so a failure (a full disk) never leaves it half written: a temp file
/// in the same folder (made with the file's permissions, so it is never more open than the
/// file), synced, then renamed over it (through a symlink to its target). A file that cannot be
/// written is refused as before; in a folder that cannot take the temp file, the file is written
/// in place. A file with other hard links is written in place too (a rename would cut it off
/// from them), and put back as it was when that write fails.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let meta = match std::fs::metadata(&target) {
        Ok(m) => {
            // a read-only file stays read-only (a rename would replace it)
            std::fs::OpenOptions::new().write(true).open(&target)?;
            Some(m)
        }
        Err(_) => None,
    };
    if meta.as_ref().is_some_and(|m| m.nlink() > 1) {
        let old = std::fs::read(&target)?;
        let put = |b: &[u8]| {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&target)?;
            f.write_all(b).and_then(|()| f.sync_all())
        };
        return put(bytes).inspect_err(|_| {
            let _ = put(&old);
        });
    }
    let mode = meta.as_ref().map(|m| m.permissions().mode() & 0o7777);
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // the save thread and a refactor may write at once: each write has its own temp file
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = format!("{}-{n}", std::process::id());
    let mut tmp = target.with_file_name(format!(".{name}.droid-lite-{pid}.tmp"));
    let mut made = create_temp(&tmp, mode);
    if made
        .as_ref()
        .is_err_and(|e| e.raw_os_error() == Some(libc::ENAMETOOLONG))
    {
        // a name near the limit: the temp file gets a short one
        tmp = target.with_file_name(format!(".droid-lite-{pid}.tmp"));
        made = create_temp(&tmp, mode);
    }
    let mut f = match made {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return std::fs::write(&target, bytes);
        }
        Err(e) => return Err(e),
    };
    let written = f
        .write_all(bytes)
        .and_then(|()| f.sync_all())
        .and_then(|()| std::fs::rename(&tmp, &target));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// A new temp file with `mode` (the file's permissions; a new file's default when `None`) from
/// the start: a file only its owner may read is never readable by others while it is written.
fn create_temp(tmp: &Path, mode: Option<u32>) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::remove_file(tmp); // one a crash left
    let f = temp_options(mode).open(tmp)?;
    if let Some(m) = mode {
        // the umask may have taken bits away, and setuid/sticky bits need a chmod
        f.set_permissions(std::fs::Permissions::from_mode(m))?;
    }
    Ok(f)
}

/// Opens a new file with `mode` already at its creation (no window where it is more open).
fn temp_options(mode: Option<u32>) -> std::fs::OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    let mut o = std::fs::OpenOptions::new();
    o.write(true)
        .create_new(true)
        .mode(mode.map_or(0o666, |m| m & 0o777));
    o
}

/// `~/.config/droid-lite` (or `$DROID_LITE_CONFIG_DIR`). Tests never touch the user's folder:
/// without the variable they get no config folder at all.
fn config_dir() -> Option<PathBuf> {
    let home = if cfg!(test) { None } else { std::env::var_os("HOME") };
    config_dir_of(std::env::var_os("DROID_LITE_CONFIG_DIR"), home)
}

/// `$DROID_LITE_CONFIG_DIR` (`var`) when it is set and not empty, as the VS Code extension reads
/// it, else `<home>/.config/droid-lite`.
fn config_dir_of(
    var: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    match var {
        Some(d) if !d.is_empty() => Some(PathBuf::from(d)),
        _ => home.map(|h| PathBuf::from(h).join(".config/droid-lite")),
    }
}

fn setting_file(name: &str) -> Option<PathBuf> {
    config_dir().map(|d| d.join(name))
}

/// Writes a project's read-only registry on a worker ([`persist_setting`]).
fn persist_readonly(root: PathBuf, paths: Vec<String>) {
    persist_setting(readonly_setting(&root), paths.join("\n"));
}

/// Writes setting `name` on a worker. Writes are numbered per setting (a per-project setting has
/// the project in its name): a slower older one never replaces a newer one of the same setting,
/// and never stops another project's.
fn persist_setting(name: String, value: String) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT.fetch_add(1, Ordering::SeqCst);
    std::thread::spawn(move || write_newest(&SETTINGS_WRITTEN, &name, seq, &value));
}

/// The newest write of each setting written by [`persist_setting`].
type Written = std::sync::Mutex<Option<HashMap<String, u64>>>;
static SETTINGS_WRITTEN: Written = std::sync::Mutex::new(None);

/// Writes write `seq` of setting `name` unless a newer one of that setting was written.
fn write_newest(written: &Written, name: &str, seq: u64, value: &str) {
    let mut written = written.lock().unwrap_or_else(|e| e.into_inner());
    let last = written
        .get_or_insert_with(HashMap::new)
        .entry(name.to_string())
        .or_default();
    if seq > *last {
        *last = seq;
        save_setting(name, value);
    }
}

/// The name of a per-project setting: `prefix` plus a hash of the project root.
fn project_setting(prefix: &str, root: &Path) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    root.hash(&mut hasher);
    format!("{prefix}-{:x}", hasher.finish())
}

/// The setting that holds a project's read-only contributor paths.
fn readonly_setting(root: &Path) -> String {
    project_setting("readonly-paths", root)
}

fn load_setting(name: &str) -> Option<String> {
    std::fs::read_to_string(setting_file(name)?).ok()
}

/// Writes a setting aside, then moves it over the old one: a crash or a full disk never leaves
/// half a file, and two writers each write their own temp file.
fn save_setting(name: &str, value: &str) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let Some(f) = setting_file(name) else { return };
    let _ = std::fs::create_dir_all(f.parent().unwrap_or(Path::new(".")));
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let tmp = f.with_file_name(format!("{name}.tmp{}-{n}", std::process::id()));
    if std::fs::write(&tmp, value)
        .and_then(|_| std::fs::rename(&tmp, &f))
        .is_err()
    {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn last_project() -> Option<PathBuf> {
    let p = PathBuf::from(std::fs::read_to_string(config_file()?).ok()?.trim());
    p.is_dir().then_some(p)
}

fn remember_project(root: &Path) {
    if let Some(f) = config_file() {
        let _ = std::fs::create_dir_all(f.parent().unwrap_or(Path::new(".")));
        let _ = std::fs::write(f, root.to_string_lossy().as_bytes());
    }
    let list = with_recent(recent_projects(), root);
    save_setting(
        "recent-projects",
        &list
            .iter()
            .map(|p| p.to_string_lossy())
            .collect::<Vec<_>>()
            .join("\n"),
    );
}

/// Projects opened before, newest first (folders that still exist), for the welcome screen.
fn recent_projects() -> Vec<PathBuf> {
    load_setting("recent-projects")
        .unwrap_or_default()
        .lines()
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .collect()
}

/// `root` moved to the front, without a duplicate, at most 8.
fn with_recent(mut list: Vec<PathBuf>, root: &Path) -> Vec<PathBuf> {
    list.retain(|p| p != root);
    list.insert(0, root.to_path_buf());
    list.truncate(8);
    list
}

/// Whether a Java file's package and a Kotlin file's package may be the same. A package written
/// over lines (`package a` / `.b`) may be read only in part, so one that is a dotted start of the
/// other also counts (the scanner keeps backticks: ``package `demo` ``).
fn same_package(java: &str, kotlin: &str) -> bool {
    let (j, k) = (java.trim_end_matches('.'), kotlin.replace('`', ""));
    let k = k.trim_end_matches('.');
    let starts = |a: &str, b: &str| a.strip_prefix(b).is_some_and(|r| r.starts_with('.'));
    j == k || starts(k, j) || starts(j, k)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readonly_registry_persists_two_projects_out_of_order() {
        // mm9 #7: project B's newer write lands before project A's older one
        let _config = e2e::config_guard();
        let written = Written::new(None);
        let (a, b) = (Path::new("/proj/a"), Path::new("/proj/b"));
        write_newest(&written, &readonly_setting(b), 2, "b.xml");
        write_newest(&written, &readonly_setting(a), 1, "a.xml");
        assert_eq!(load_setting(&readonly_setting(a)).as_deref(), Some("a.xml"));
        assert_eq!(load_setting(&readonly_setting(b)).as_deref(), Some("b.xml"));
        // within one project the older write still loses
        write_newest(&written, &readonly_setting(a), 4, "a2.xml");
        write_newest(&written, &readonly_setting(a), 3, "a-old.xml");
        assert_eq!(load_setting(&readonly_setting(a)).as_deref(), Some("a2.xml"));
        // written aside and moved over: no temp file is left
        let dir = setting_file("x").unwrap().parent().unwrap().to_path_buf();
        let tmp = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .count();
        assert_eq!(tmp, 0);
    }

    /// The child half of the full-disk test: runs only in the process it starts.
    #[test]
    fn write_atomic_child() {
        let Some(file) = std::env::var_os("DL_FULL_DISK_FILE") else {
            return;
        };
        std::fs::write(PathBuf::from(&file).with_extension("ran"), "").unwrap();
        // SAFETY: this process runs only this test; a write past 16 bytes fails (EFBIG) as on a
        // full disk, instead of ending the process
        unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            let limit = libc::rlimit {
                rlim_cur: 16,
                rlim_max: 16,
            };
            assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
        }
        assert!(write_atomic(Path::new(&file), &[b'n'; 100]).is_err());
    }

    #[test]
    fn a_tab_opened_again_never_repeats_a_text_version_of_the_old_one() {
        let p = Path::new("/p/A.kt");
        let mut old = Tab::open(p, "class A\n".into());
        old.reanalyse();
        let mut seen = vec![old.rev];
        old.mark_edited();
        seen.push(old.rev);
        old.reanalyse();
        seen.push(old.rev);
        // closed; the file changed on disk; opened again
        let mut again = Tab::open(p, "class B\n".into());
        assert!(!seen.contains(&again.rev));
        again.reanalyse();
        assert!(
            !seen.contains(&again.rev),
            "{} is one of {seen:?}",
            again.rev
        );
    }

    #[test]
    fn a_save_that_fails_halfway_leaves_the_file_as_it_was() {
        let dir = std::env::temp_dir().join(format!("droid-lite-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("A.kt");
        std::fs::write(&file, "class A").unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "app::tests::write_atomic_child", "--test-threads=1"])
            .env("DL_FULL_DISK_FILE", &file)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        let ran = file.with_extension("ran").exists();
        let kept = std::fs::read_to_string(&file).unwrap();
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name())
            .collect();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(status.success() && ran, "{status:?}");
        assert_eq!(kept, "class A", "the old text is still there");
        assert_eq!(left.len(), 2, "no temp file is left: {left:?}");
    }

    #[test]
    fn a_save_keeps_the_file_mode_and_never_writes_a_read_only_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("droid-lite-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("gradlew");
        std::fs::write(&file, "old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o750)).unwrap();
        write_atomic(&file, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o750);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(write_atomic(&file, b"newer").is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_temp_file_is_never_more_open_than_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("droid-lite-tmpmode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join(".A.tmp");
        let f = temp_options(Some(0o600)).open(&tmp).unwrap();
        let mode = f.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "from its creation, before any chmod");
        drop(f);
        let f = create_temp(&tmp, Some(0o640)).unwrap();
        assert_eq!(f.metadata().unwrap().permissions().mode() & 0o777, 0o640, "one a crash left is replaced");
        drop(f);
        let secret = dir.join("secret.properties");
        std::fs::write(&secret, "key=1").unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_atomic(&secret, b"key=2").unwrap();
        assert_eq!(std::fs::metadata(&secret).unwrap().permissions().mode() & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hard_linked_file_keeps_its_links() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("droid-lite-hardlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("A.kt"), dir.join("B.kt"));
        std::fs::write(&a, "old").unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        write_atomic(&a, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "new", "the other link sees the save");
        assert_eq!(std::fs::metadata(&a).unwrap().ino(), std::fs::metadata(&b).unwrap().ino());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_name_near_the_limit_still_saves() {
        let dir = std::env::temp_dir().join(format!("droid-lite-longname-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("{}.kt", "N".repeat(240)));
        std::fs::write(&file, "old").unwrap();
        write_atomic(&file, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temp file is left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_config_dir_variable_counts_as_unset() {
        let home = Some("/h".into());
        assert_eq!(
            config_dir_of(Some("".into()), home.clone()),
            Some(PathBuf::from("/h/.config/droid-lite")),
            "as the VS Code extension reads it"
        );
        assert_eq!(
            config_dir_of(None, home.clone()),
            Some(PathBuf::from("/h/.config/droid-lite"))
        );
        assert_eq!(
            config_dir_of(Some("/c".into()), home),
            Some(PathBuf::from("/c"))
        );
        assert_eq!(config_dir_of(Some("".into()), None), None);
    }

    #[test]
    fn scope_heads_follow_indentation_and_skip_closers_and_annotations() {
        let src = "class Home {\n    @Composable\n    fun Screen() {\n        Column {\n\n            Text()\n        }\n    }\n}";
        let lines: Vec<&str> = src.split('\n').collect();
        assert_eq!(
            scope_heads(&lines, 5),
            vec![0, 2, 3],
            "class, fun, Column for Text()"
        );
        assert_eq!(
            scope_heads(&lines, 4),
            vec![0, 2, 3],
            "a blank line belongs to the block it splits"
        );
        assert_eq!(
            scope_heads(&lines, 7),
            vec![0],
            "the fun's closing brace sits in the class"
        );
        assert_eq!(scope_heads(&lines, 0), Vec::<usize>::new());
        let xml = "<LinearLayout>\n    <TextView\n        android:text=\"a\" />\n</LinearLayout>";
        let lines: Vec<&str> = xml.split('\n').collect();
        assert_eq!(
            scope_heads(&lines, 2),
            vec![0, 1],
            "XML tags open scopes too"
        );
        assert_eq!(indent_level(&lines, 2), 3);
        let gap = ["a {", "        x", "", "    y", "}"];
        assert_eq!(
            indent_level(&gap, 2),
            2,
            "a blank line takes the smaller neighbour"
        );
    }

    #[test]
    fn recent_projects_move_to_the_front_without_duplicates_and_keep_eight() {
        let p = |s: &str| PathBuf::from(s);
        let list: Vec<PathBuf> = (0..8).map(|i| p(&format!("/p{i}"))).collect();
        let out = with_recent(list, &p("/p3"));
        assert_eq!(out[0], p("/p3"));
        assert_eq!(out.len(), 8);
        assert_eq!(out.iter().filter(|x| **x == p("/p3")).count(), 1);
        let out = with_recent(out, &p("/new"));
        assert_eq!((out[0].clone(), out.len()), (p("/new"), 8));
        assert!(!out.contains(&p("/p7")), "the oldest drops off");
    }

    #[test]
    fn word_bounds_and_imports() {
        assert_eq!(word_bounds("val fooBar = 1", 6), (4, 10));
        assert_eq!(word_bounds("a.b", 2), (2, 3));
        let s = "package a.b\n\nimport x.Y\nimport x.Z\n\nfun f() {}\n";
        assert_eq!(&s[import_position(s)..], "\nfun f() {}\n");
        let s = "package a.b\n\nfun f() {}\n";
        assert_eq!(&s[import_position(s)..], "fun f() {}\n");
        assert_eq!(import_position("fun f() {}"), 0);
    }

    #[test]
    fn parses_kotlin_compiler_locations() {
        let (p, l, c) = compiler_location(
            "e: file:///Users/me/app/src/Main.kt:12:5 Unresolved reference 'foo'.",
        )
        .unwrap();
        assert_eq!(
            (p.to_str().unwrap(), l, c),
            ("/Users/me/app/src/Main.kt", 12, 5)
        );
        assert!(compiler_location("BUILD SUCCESSFUL").is_none());
    }

    #[test]
    fn new_window_runs_this_app_on_the_picked_project() {
        let c = window_command(Path::new("/some/project")).unwrap();
        assert_eq!(
            Path::new(c.get_program()),
            std::env::current_exe().unwrap().as_path()
        );
        assert_eq!(c.get_args().collect::<Vec<_>>(), ["/some/project"]);
        for km in [Keymap::Eclipse, Keymap::AndroidStudio] {
            assert_eq!(keymap::text(km, Action::NewWindow), "⇧⌘N");
        }
    }

    #[test]
    fn a_java_package_read_in_part_may_be_the_kotlin_one() {
        assert!(super::same_package("a.b", "a.b"));
        assert!(super::same_package("a.b", "`a`.b"));
        assert!(super::same_package("a.", "a.b"), "`package a.` / `b;`");
        assert!(super::same_package("a", "a.b"), "`package a` / `.b;`");
        assert!(super::same_package("a.b", "a"), "a Kotlin package over lines");
        assert!(super::same_package("", ""));
        assert!(!super::same_package("a.b", "a.c"));
        assert!(!super::same_package("a", "ab"));
        assert!(!super::same_package("", "a"));
    }
}
