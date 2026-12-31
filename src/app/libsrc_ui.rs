//! Go to declaration on a library or Android SDK call, like Android Studio: the exact declaration
//! (the overload whose parameter types take the arguments best, weighed across the class and,
//! breadth first, all its supertypes; an extension function by its receiver) in the source, opened
//! read-only. A missing source is downloaded first, on a worker thread with a status line, and
//! cached; when there is no source at all, a stub made from the class file is shown instead. The
//! whole lookup (jars, sources, the supertype walk, the stub) runs on a worker: the editor never
//! waits for it.

use super::{App, Tab};
use crate::index::Hit;
use crate::libs::Libraries;
use crate::libsrc::{self, Fetch, Members};
use crate::resolve::LibCall;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

/// A failed download is tried again after this long (a network blip is not for the session).
const RETRY_AFTER: Duration = Duration::from_secs(600);
/// How many supertypes up, and how many classes in all, a member is looked for.
const MAX_DEPTH: usize = 8;
const MAX_CLASSES: usize = 40;
/// How many library functions of the name are read to match an extension's receiver.
const MAX_EXTENSION_FILES: usize = 30;

/// A walk step: candidate classes (name, nested guess) and the depth.
type Step = (Vec<(String, bool)>, usize);
/// The project's compile SDK by project root, shared with the lookup workers.
type ApiCache = Arc<std::sync::Mutex<Option<(PathBuf, Option<u32>)>>>;

/// A running download: its key, whether Find usages wants it, and how it ended.
type Download = (String, bool, Receiver<Result<(), String>>);

/// Downloads of sources, and lookups on a worker.
#[derive(Default)]
pub(super) struct Fetches {
    /// The downloads running (one Find usages wants is always told when it ends).
    running: Vec<Download>,
    /// What each download is, for the status line ("Android 36 SDK sources").
    labels: HashMap<String, String>,
    /// How each download ended, and when.
    pub ended: HashMap<String, (Result<(), String>, Instant)>,
    /// The download key and the jump to make once it ends.
    waiting: Option<(String, Jump)>,
    /// A jump's lookup on a worker.
    looking: Option<Receiver<Looked>>,
    /// The navigation number the waiting or looking jump started under: once the user moved on
    /// it is dropped.
    nav: Option<u64>,
    /// Find usages' lookup: only fetches a missing source.
    prefetch: Option<Receiver<Looked>>,
    /// The library call whose Find usages were approximate (a source was missing): searched
    /// again when a download ends.
    pub usages_again: Option<(LibCall, String, PathBuf)>,
    /// The stubs shown (their paths name no file): Back, Recent files open them again.
    pub stubs: HashMap<PathBuf, String>,
    pub(super) chain_stubs: HashMap<PathBuf, String>,
    /// Find usages' searches: a newer one makes an older one stop.
    pub usages_gen: Arc<AtomicU64>,
    /// The project's compile SDK, read once per project root (on a worker).
    api: ApiCache,
    /// How many downloads ran (tests check a cached source is not downloaded again).
    pub started: usize,
}

impl Fetches {
    pub(super) fn stub_text(&self, path: &Path) -> Option<String> {
        self.stubs.get(path).or_else(|| self.chain_stubs.get(path)).cloned()
    }

    /// Drops a jump still waiting for a download or a lookup (the user went elsewhere).
    /// The compile SDK is read from the build files again at the next lookup.
    pub(super) fn forget_compile_sdk(&mut self) {
        if let Ok(mut a) = self.api.lock() {
            *a = None;
        }
    }

    pub(super) fn cancel(&mut self) {
        self.waiting = None;
        self.looking = None;
        self.nav = None;
    }
}

/// What a jump needs to look again after a download: the call and the file's imports.
#[derive(Clone, Debug)]
struct Jump {
    call: LibCall,
    imports: Vec<String>,
    /// The package of the file it was asked in (a class under the same root is the project's).
    package: String,
    /// Downloads this jump has run (each brings it back to look again): capped.
    downloads: u8,
    /// Where it was asked (file, offset): for the name search when the libraries have nothing.
    from: Option<Origin>,
}

/// `java.lang` classes common in Android code (a receiver of these needs the SDK's sources).
const JAVA_LANG: &[&str] = &[
    "Thread",
    "Runnable",
    "System",
    "Math",
    "Object",
    "Integer",
    "Long",
    "Double",
    "Float",
    "Boolean",
    "Character",
    "Runtime",
    "Process",
    "Class",
    "ClassLoader",
    "Iterable",
    "Comparable",
    "Enum",
    "ThreadLocal",
    "StringBuffer",
];

/// Where a jump was asked: file, the name's start, the file's version.
type Origin = (PathBuf, usize, u64);

/// `q` is under the same two-part root as `package` (`com.demo.gen.X` and `com.demo.loc`): a
/// class of the project's own (a generated one), not a library's.
fn same_root(q: &str, package: &str) -> bool {
    let root = |s: &str| s.split('.').take(2).collect::<Vec<_>>().join(".");
    !package.is_empty() && root(q) == root(package)
}

/// The downloads one jump may run (a class's SDK sources, then a library's): no chain.
const MAX_JUMP_DOWNLOADS: u8 = 2;

/// A class file inside a jar or `.aar`: for a stub when no source can be had.
#[derive(Clone, Debug)]
struct ClassFile {
    archive: PathBuf,
    entry: String,
    qualified: String,
}

/// What a lookup found.
enum Looked {
    /// The declarations that fit (one opens; several go to the picker): file, offset, line.
    Found(Vec<(PathBuf, usize, String)>),
    /// The source this needs is missing: this download brings it.
    Fetch(Fetch, Jump),
    /// No source can be had: a stub (its path, text and the member's offset) and why.
    Stub(PathBuf, String, Option<usize>, String),
    Chain(Vec<ChainRead>),
    /// A library source from a jar, read on a worker for a new tab (None: it could not be read):
    /// where it opens, and the declaration name and `line:col` to go to then.
    Read {
        path: PathBuf,
        at: usize,
        text: Option<String>,
        name: String,
        line: Option<(usize, usize)>,
    },
    /// Not found: why, and the call with where it was asked (one with a fallback is looked up
    /// by name there).
    NotFound(String, Option<(LibCall, Option<Origin>)>),
    /// Find usages: nothing to fetch.
    Nothing,
}

/// Where a class's source is.
enum Source {
    Text(PathBuf),
    Missing(Fetch, Option<ClassFile>),
}

/// What every lookup reads besides the call (shared by Find usages' checks).
#[derive(Clone)]
pub(super) struct LookupBase {
    root: PathBuf,
    sdk: Option<PathBuf>,
    api: Option<u32>,
    /// The project's compile SDK, shared: the first lookup of a project reads it from `scripts`.
    api_cache: ApiCache,
    scripts: Vec<PathBuf>,
    /// The project's repositories, read once per lookup (on its worker).
    repos: std::sync::OnceLock<Vec<String>>,
    libs: Arc<Libraries>,
    /// The project's libraries are still being read: a class not found may be one of them.
    libs_loading: bool,
    /// Downloads that may not run (again): done but the class was not in them (None), or failed
    /// lately (the error), for the stub's note.
    blocked: HashMap<String, Option<String>>,
}

/// Declarations read from one confirmed source or rendered class file.
struct ChainRead {
    path: PathBuf,
    text: String,
    members: Vec<libsrc::ChainMember>,
    stub: bool,
}

/// One lookup, sent to the worker.
struct Lookup {
    jump: Jump,
    /// Find usages: only find what to fetch, open nothing.
    fetch_only: bool,
    base: LookupBase,
}

impl App {
    /// Go to declaration on a library member call ([`crate::resolve::Res::Lib`]).
    pub(super) fn goto_lib_call(&mut self, call: LibCall, at: usize) {
        let jump = Jump {
            package: call.chain_package.clone().unwrap_or_else(|| self.active_package()),
            call,
            imports: self.active_imports(),
            downloads: 0,
            // the name's start, for the name search if the libraries have nothing
            from: self
                .tabs
                .get(self.active)
                .map(|t| (t.path.clone(), at, t.rev)),
        };
        self.fetches.nav = Some(self.nav);
        self.look(jump, false);
    }

    /// The source of a library member call fetched when it is missing, without opening it (Find
    /// usages, so the declaration is there when wanted).
    pub(super) fn fetch_lib_source(&mut self, call: LibCall) {
        let jump = Jump {
            call,
            imports: self.active_imports(),
            package: self.active_package(),
            downloads: 0,
            from: None,
        };
        self.look(jump, true);
    }

    /// A jump's lookup is running (tests wait for it).
    #[cfg(test)]
    pub(super) fn lib_reading(&self) -> bool {
        self.fetches.looking.is_some()
    }

    /// The user went elsewhere (a new jump, a file, a tab): a jump still waiting for a download or
    /// a lookup is dropped.
    pub(super) fn cancel_lib_jump(&mut self) {
        self.fetches.cancel();
    }

    /// The download a Find usages waits for ended (`key`): it is searched again, now exactly.
    pub(super) fn usages_after_download(&mut self, key: &str) {
        match self.fetches.usages_again.take() {
            // only from the file it was asked in (its imports name the class)
            Some((call, k, path)) if k == key => {
                if self.tabs.get(self.active).is_some_and(|t| t.path == path)
                    && let Some(ctx) = self.ctx.clone()
                {
                    self.search_again(|a| a.search_lib_usages(call, &ctx));
                }
            }
            other => self.fetches.usages_again = other,
        }
    }

    /// A project opened: nothing of the last one's lookups or downloads is kept (its sources
    /// folders and repositories may differ).
    pub(super) fn reset_lib_lookups(&mut self) {
        self.nav += 1; // another project: every waiting jump is dropped
        self.cancel_lib_jump();
        self.fetches.prefetch = None;
        self.fetches.usages_again = None;
        self.fetches.api = Default::default();
        // another project: its sources folders may differ, so each download may run again
        self.fetches.ended.clear();
    }

    /// The package of the open file.
    pub(super) fn active_package(&self) -> String {
        self.tabs
            .get(self.active)
            .and_then(|t| {
                t.text
                    .lines()
                    .find_map(|l| l.trim().strip_prefix("package "))
                    .map(|p| p.trim_end_matches(';').trim().to_string())
            })
            .unwrap_or_default()
    }

    /// The imports of the open file (where a class known only by its simple name may be nested).
    pub(super) fn active_imports(&self) -> Vec<String> {
        self.tabs
            .get(self.active)
            .map(|t| imports_of(&t.text))
            .unwrap_or_default()
    }

    /// What a lookup reads besides the call; None without a project.
    pub(super) fn lookup_base(&mut self) -> Option<LookupBase> {
        let p = self.project.as_ref()?;
        let root = p.root.clone();
        let sdk = libsrc::sdk_dir();
        // the compile SDK is read on the worker the first time (build scripts can be many)
        let api = self
            .fetches
            .api
            .lock()
            .ok()
            .and_then(|a| a.as_ref().filter(|(r, _)| *r == root).map(|(_, api)| *api))
            .flatten();
        let scripts: Vec<PathBuf> = p
            .files
            .iter()
            .filter(|f| f.extension().is_some_and(|e| e == "kts" || e == "gradle"))
            .cloned()
            .collect();
        let blocked = self
            .fetches
            .ended
            .iter()
            .filter_map(|(k, (r, at))| match r {
                Ok(()) => Some((k.clone(), None)),
                Err(e) if at.elapsed() < RETRY_AFTER => Some((k.clone(), Some(e.clone()))),
                Err(_) => None,
            })
            .collect();
        Some(LookupBase {
            root,
            sdk,
            api,
            api_cache: self.fetches.api.clone(),
            scripts,
            repos: std::sync::OnceLock::new(),
            libs: self.libs.clone(),
            libs_loading: self.libs_rx.is_some(),
            blocked,
        })
    }

    /// Starts a lookup on a worker ([`App::poll_fetches`] takes its result).
    fn look(&mut self, jump: Jump, fetch_only: bool) {
        let Some(base) = self.lookup_base() else {
            if !fetch_only {
                self.status = "Open a project to go to library declarations".into();
            }
            return;
        };
        let lookup = Lookup {
            jump,
            fetch_only,
            base,
        };
        let (tx, rx) = channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            #[cfg(test)]
            super::hold::wait(&super::hold::LOOKUP);
            let looked = match lookup.run() {
                // the one result's text too: a jar read would stall the editor
                Looked::Found(h) if !fetch_only && h.len() == 1 && crate::libs::is_archive_path(&h[0].0) => {
                    let (path, at, _) = h.into_iter().next().unwrap();
                    let text = crate::libs::read_entry(&path);
                    Looked::Read { path, at, text, name: String::new(), line: None }
                }
                l => l,
            };
            let _ = tx.send(looked);
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
        if fetch_only {
            self.fetches.prefetch = Some(rx);
        } else {
            self.fetches.looking = Some(rx);
        }
    }

    /// Downloads a missing source on a worker (once per key at a time); the jump goes on when it
    /// ends ([`App::poll_fetches`]).
    fn start_fetch(&mut self, fetch: Fetch, mut jump: Jump, open: bool) {
        jump.downloads += 1;
        let key = fetch.key();
        let label = fetch.label();
        // it ended (maybe while the lookup ran) and its result is still on disk, or it failed
        // lately: look again, which now sees how it ended (the source, or the stub), never a
        // second download (a deleted result downloads again)
        if let Some((r, at)) = self.fetches.ended.get(&key)
            && (r.is_ok() && libsrc::already_there(&fetch)
                || r.is_err() && at.elapsed() < RETRY_AFTER)
        {
            if open {
                self.look(jump, false);
            }
            return;
        }
        if open {
            self.fetches.waiting = Some((key.clone(), jump));
        }
        self.status = if open {
            format!("Downloading {label}… (the editor keeps working)")
        } else {
            format!("Downloading {label} for the declaration… (the editor keeps working)")
        };
        if let Some(r) = self.fetches.running.iter_mut().find(|(k, ..)| *k == key) {
            r.1 |= !open;
            return;
        }
        let (tx, rx) = channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            #[cfg(test)]
            super::hold::wait(&super::hold::FETCH);
            let _ = tx.send(libsrc::fetch(&fetch));
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
        self.fetches.labels.insert(key.clone(), label.clone());
        self.fetches.running.push((key, !open, rx));
        self.fetches.started += 1;
    }

    /// A finished download looks again for the jump that waited for it (then the source is there,
    /// or the stub is shown) and runs approximate Find usages again; a finished lookup opens what
    /// it found. A jump made before the user moved on (`nav`) is dropped; its download still
    /// finishes and is kept, without a message over a newer one.
    pub(super) fn poll_fetches(&mut self) {
        if self.fetches.nav.is_some_and(|n| n != self.nav) {
            self.fetches.cancel();
        }
        let mut done = Vec::new();
        self.fetches.running.retain(|(k, usages, rx)| match rx.try_recv() {
            Ok(r) => {
                done.push((k.clone(), *usages, r));
                false
            }
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => {
                done.push((k.clone(), *usages, Err("the download stopped".into())));
                false
            }
        });
        for (key, usages, r) in done {
            let wanted = usages || self.fetches.waiting.as_ref().is_some_and(|(k, _)| *k == key);
            if wanted {
                self.status = match &r {
                    Ok(()) => format!(
                        "Downloaded {}",
                        self.fetches.labels.get(&key).unwrap_or(&key)
                    ),
                    Err(e) => format!("Download failed: {e}"),
                };
            } else if let Some(label) = self.fetches.labels.get(&key)
                && self.status.starts_with(&format!("Downloading {label}"))
            {
                self.status.clear(); // its own progress line, nothing newer
            }
            self.fetches.ended.insert(key.clone(), (r, Instant::now()));
            match self.fetches.waiting.take() {
                Some((wk, jump)) if wk == key => self.look(jump, false),
                other => self.fetches.waiting = other,
            }
            self.usages_after_download(&key);
        }
        if let Some(looked) = take(&mut self.fetches.prefetch, &mut self.status)
            && let Looked::Fetch(fetch, jump) = looked
        {
            self.start_fetch(fetch, jump, false);
        }
        match take(&mut self.fetches.looking, &mut self.status) {
            Some(Looked::Fetch(fetch, jump)) => self.start_fetch(fetch, jump, true),
            Some(Looked::Found(hits)) => self.open_found(hits),
            Some(Looked::Stub(path, text, at, why)) => self.open_stub(path, text, at, why),
            Some(Looked::Read { path, at, text, name, line }) => {
                self.fetches.nav = None;
                match text.or_else(|| self.fetches.stub_text(&path)) {
                    Some(text) => {
                        // a library source is read-only, a project file as it is protected
                        let archive = crate::libs::is_archive_path(&path);
                        let readonly = archive || self.write_protected(&path);
                        if !archive {
                            // a change since the worker read it had no tab and was not read
                            self.disk_recheck.push(path.clone());
                        }
                        self.land_file(&path, Some(at), Some(super::Preread { text, readonly }));
                        self.after_open(&path, at, &name, line);
                    }
                    None => self.status = format!("Cannot read {}", path.display()),
                }
            }
            Some(Looked::Chain(reads)) => {
                let stubs = &mut self.fetches.chain_stubs;
                if stubs.len() + reads.iter().filter(|r| r.stub && !stubs.contains_key(&r.path)).count() > 50 {
                    stubs.clear();
                }
                // one member: open it with the text the worker read, not a second archive read
                if let [read] = reads.as_slice() && let [m] = read.members.as_slice() {
                    let (path, at, text) = (read.path.clone(), m.offset, read.text.clone());
                    if read.stub {
                        stubs.insert(path.clone(), text.clone());
                    }
                    self.fetches.nav = None;
                    self.open_file_text(&path, Some(at), Some(super::Preread { text, readonly: true }));
                    return;
                }
                let mut hits = Vec::new();
                for read in reads {
                    hits.extend(read.members.iter().map(|m| (read.path.clone(), m.offset, line_at(&read.text, m.offset))));
                    if read.stub {
                        stubs.insert(read.path, read.text);
                    }
                }
                self.open_found(hits);
            }
            Some(Looked::NotFound(why, Some((c, Some((path, at, rev))))))
                if c.fallback
                    && self
                        .tabs
                        .get(self.active)
                        .is_some_and(|t| t.path == path && t.rev == rev) =>
            {
                // not a library member after all (a name of the project's or the standard
                // library's): the name search, as before (not after an edit: `at` may be stale)
                self.status = why;
                if c.fallback_decls.is_empty() {
                    self.goto_named(c.member, path, at);
                } else {
                    let defs = c.fallback_decls.iter().filter_map(|d| self.decl_hit(d)).collect();
                    self.goto_defs(c.member, path, at, defs);
                }
            }
            Some(Looked::NotFound(why, _)) => self.status = why,
            Some(Looked::Nothing) | None => {}
        }
    }

    /// Opens a library source from a jar in a new tab with its text read on a worker (a big jar
    /// would stall the frame), then goes to `name` or `line` ([`App::after_open`]); dropped like a
    /// lookup once the user moved on (`nav`). A file Go to File lists by name only
    /// ([`crate::project::Project::other`]) is read the same way: it may be large. False when
    /// nothing waits: its tab is open, or it is neither (the caller opens it).
    pub(super) fn open_lib_later(&mut self, path: &Path, at: usize, name: &str, line: Option<(usize, usize)>) -> bool {
        let other = self.project.as_ref().is_some_and(|p| p.other.binary_search_by(|f| f.as_path().cmp(path)).is_ok());
        if !(other || crate::libs::is_archive_path(path)) || self.tabs.iter().any(|t| t.path == path) {
            return false;
        }
        // an older jump (one waiting for a download too) gives way to this one
        self.fetches.cancel();
        let (tx, rx) = channel();
        let ctx = self.ctx.clone();
        let (path, name) = (path.to_path_buf(), name.to_string());
        std::thread::spawn(move || {
            #[cfg(test)]
            super::hold::wait(&super::hold::LOOKUP);
            let read = match other {
                true => super::read_other(&path).map(Some),
                false => Ok(crate::libs::read_entry(&path)),
            };
            let _ = tx.send(match read {
                Ok(text) => Looked::Read { path, at, text, name, line },
                Err(why) => Looked::NotFound(why, None),
            });
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
        self.fetches.looking = Some(rx);
        self.fetches.nav = Some(self.nav);
        true
    }

    /// A library class or top-level function that has no source: a read-only stub of its class
    /// file (the file facade for a function), read on a worker as a jar or an aar can be big.
    pub(super) fn open_class_stub(&mut self, archives: Vec<PathBuf>, package: String, name: String, is_type: bool) {
        self.fetches.cancel();
        let (tx, rx) = channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            #[cfg(test)]
            super::hold::wait(&super::hold::LOOKUP);
            let _ = tx.send(class_stub(&archives, &package, &name, is_type));
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
        self.fetches.looking = Some(rx);
        self.fetches.nav = Some(self.nav);
    }

    /// One fitting declaration opens; several that fit as well go to the picker.
    fn open_found(&mut self, hits: Vec<(PathBuf, usize, String)>) {
        self.fetches.nav = None;
        if let [(path, at, _)] = hits.as_slice() {
            self.open_file(&path.clone(), Some(*at));
            return;
        }
        let n = hits.len();
        let hits = hits
            .into_iter()
            .map(|(path, offset, detail)| Hit {
                name: path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                detail,
                path,
                offset,
                score: 0,
            })
            .collect();
        self.pick(format!("{n} declarations fit"), hits);
    }

    /// The stub of a class without source, read-only, at the member when it can tell.
    fn open_stub(&mut self, path: PathBuf, text: String, at: Option<usize>, why: String) {
        self.fetches.nav = None;
        if let Some(t) = self.tabs.get(self.active) {
            // Back returns to the call, as after any jump
            super::push_capped(&mut self.history, (t.path.clone(), t.cursor));
            self.forward.clear();
        }
        let i = match self.tabs.iter().position(|t| t.path == path) {
            // every stub of a class has the same text (`libsrc::STUB_NOTE`), so `at` fits an open one
            Some(i) => i,
            None => {
                if self.fetches.stubs.len() >= 50 {
                    self.fetches.stubs.clear(); // a few kept is enough for Back and Recent files
                }
                self.fetches.stubs.insert(path.clone(), text.clone());
                let mut tab = Tab::open(&path, text);
                tab.readonly = true;
                tab.reanalyse();
                self.tabs.push(tab);
                self.tabs.len() - 1
            }
        };
        self.active = i;
        self.tabs[i].goto = at;
        self.status = why;
        // the end of the jump, not the user moving on: kotlin-lsp's answer for it may still come
        self.nav_seen.0 = Some(path);
    }
}

/// A call as Find usages tells calls apart: its file (only when the class is not qualified, as
/// the file's imports then decide), receiver class (simple, qualified) and argument types.
type CallKey = (Option<PathBuf>, String, Option<String>, String, bool);
/// A declaration: its file and offset.
type Decl = (PathBuf, usize);

/// The class file declares `member`: a method of that name, its getter or setter (a Kotlin
/// property), or a field.
fn declares(info: &crate::classfile::ClassInfo, member: &str) -> bool {
    let cap: String = member
        .chars()
        .take(1)
        .flat_map(char::to_uppercase)
        .chain(member.chars().skip(1))
        .collect();
    let names = [
        member.to_string(),
        format!("get{cap}"),
        format!("is{cap}"),
        format!("set{cap}"),
    ];
    // a Kotlin function with an inline-class parameter (Dp, Duration) is `name-<hash>` there
    let mangled = |n: &str| {
        n.split_once('-')
            .is_some_and(|(base, _)| names.iter().any(|x| x == base))
    };
    info.stub_methods()
        .any(|(n, _, access)| access & 0x0005 != 0 && (names.contains(n) || mangled(n)))
        || info.fields.iter().any(|(f, access)| f == member && access & 0x1000 == 0 && access & 0x0005 != 0)
}

/// How a library Find usages came out.
pub(super) enum UsagesState {
    /// Each call checked against the declaration.
    Exact,
    /// The declaration's source is downloading (this key): calls on the same class for now.
    Downloading(String),
    /// The declaration has no source (a stub, not found, or several fit): calls on the same class.
    NoSource,
    /// No library class of that name (a generated or unindexed project class): searched by name.
    NotLibrary,
}

/// Find usages of a library call, exactly: the candidate calls (same member, as many arguments,
/// argument types that can match) that lead to the same declaration as `target`. When the target's
/// declaration cannot be read yet (its source is missing), the candidates on the same class are
/// kept and the result says it is approximate (true). `stale()`: a newer search started.
pub(super) fn exact_usages(
    base: LookupBase,
    target: LibCall,
    target_imports: Vec<String>,
    target_package: String,
    cands: Vec<(super::FoundLine, LibCall)>,
    stale: impl Fn() -> bool,
) -> Option<(Vec<super::FoundLine>, UsagesState)> {
    let decl = |call: LibCall, imports: Vec<String>| -> Option<Decl> {
        let l = Lookup {
            jump: Jump {
                call,
                imports,
                package: String::new(),
                downloads: 0,
                from: None,
            },
            fetch_only: false,
            base: base.clone(),
        };
        match l.run() {
            Looked::Found(h) if h.len() == 1 => Some((h[0].0.clone(), h[0].1)),
            _ => None,
        }
    };
    let target_look = Lookup {
        jump: Jump {
            call: target.clone(),
            imports: target_imports,
            package: target_package,
            downloads: 0,
            from: None,
        },
        fetch_only: false,
        base: base.clone(),
    }
    .run();
    let (want, state) = match target_look {
        Looked::Found(h) if h.len() == 1 => (Some((h[0].0.clone(), h[0].1)), UsagesState::Exact),
        Looked::Fetch(f, _) => (None, UsagesState::Downloading(f.key())),
        Looked::NotFound(_, Some((c, _))) if c.fallback => (None, UsagesState::NotLibrary),
        _ => (None, UsagesState::NoSource),
    };
    let mut known: HashMap<CallKey, Option<Decl>> = HashMap::new();
    let mut imports: HashMap<PathBuf, Vec<String>> = HashMap::new();
    let mut out = Vec::new();
    for (line, c) in cands {
        if stale() {
            return None;
        }
        let keep = match &want {
            None => super::xref::same_lib_call(&c, &target), // nothing to compare with yet
            Some(w) => {
                let key = (
                    c.qualified.is_none().then(|| line.path.clone()),
                    c.class.clone(),
                    c.qualified.clone(),
                    format!("{:?}", c.args),
                    c.java, // a Java caller widens numbers further
                );
                let got = match known.get(&key) {
                    Some(g) => g.clone(),
                    None => {
                        let im = imports
                            .entry(line.path.clone())
                            .or_insert_with(|| {
                                std::fs::read_to_string(&line.path)
                                    .map(|t| imports_of(&t))
                                    .unwrap_or_default()
                            })
                            .clone();
                        let g = decl(c.clone(), im);
                        known.insert(key, g.clone());
                        g
                    }
                };
                match got {
                    Some(g) => g == *w,
                    None => super::xref::same_lib_call(&c, &target),
                }
            }
        };
        if keep {
            out.push(line);
        }
    }
    Some((out, state))
}

/// A finished lookup from `slot`; a lookup that died (a bug in it) clears the slot and says so.
fn take(slot: &mut Option<Receiver<Looked>>, status: &mut String) -> Option<Looked> {
    let rx = slot.as_ref()?;
    match rx.try_recv() {
        Ok(l) => {
            *slot = None;
            Some(l)
        }
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => {
            *slot = None;
            *status = "The library lookup stopped unexpectedly".into();
            None
        }
    }
}

/// `import a.b.C` lines of a file (not `*` or aliases).
fn imports_of(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("import "))
        .map(|l| l.trim_end_matches(';').trim().to_string())
        .filter(|l| !l.ends_with('*') && !l.contains(" as "))
        .collect()
}

/// The class part of a qualified name, nested classes kept (`a.b.Outer.Inner` gives
/// `Outer.Inner`): what [`libsrc::find_member`] looks in.
fn class_path(q: &str) -> String {
    let parts: Vec<&str> = q.split('.').collect();
    let k = parts
        .iter()
        .position(|s| s.starts_with(char::is_uppercase))
        .unwrap_or(parts.len().saturating_sub(1));
    parts[k..].join(".")
}

/// One class's declarations of the member, scored for the walk.
struct Level {
    depth: usize,
    score: usize,
    /// Its weakest argument's score.
    worst: usize,
    hits: Vec<(PathBuf, usize, String)>,
}

impl Lookup {
    /// On a worker: the declarations the call means, weighed across the class and its supertypes
    /// (breadth first: the best fit wins, the nearest of equal ones), else its extension functions;
    /// else the download that would bring a missing source, or the stub. Find usages
    /// (`fetch_only`) walks the same way and only answers what to fetch.
    fn run(mut self) -> Looked {
        if self.base.api.is_none()
            && let Some(sdk) = &self.base.sdk
        {
            let known = self.base.api_cache.lock().ok().and_then(|a| {
                a.as_ref()
                    .filter(|(r, _)| *r == self.base.root)
                    .map(|(_, api)| *api)
            });
            self.base.api = match known {
                Some(api) => api,
                None => {
                    let api = libsrc::compile_sdk(&self.base.root, &self.base.scripts, sdk);
                    if let Ok(mut a) = self.base.api_cache.lock() {
                        *a = Some((self.base.root.clone(), api));
                    }
                    api
                }
            };
        }
        if !self.fetch_only && self.jump.call.via.is_some() {
            return self.run_chain();
        }
        if self.jump.call.builtin {
            // a Kotlin type: a standard library extension (its members have no source to read)
            if self.fetch_only {
                return Looked::Nothing;
            }
            let mut receivers: Vec<String> = vec![self.jump.call.class.clone()];
            receivers.extend(
                libsrc::kotlin_supers(&self.jump.call.class)
                    .iter()
                    .map(|s| s.to_string()),
            );
            return self.extensions(&receivers, None);
        }
        self.widen_args();
        let call = self.jump.call.clone();
        // the receiver's class: an import names it for sure; else each candidate is a class to
        // look in (with whether it is a nested-class guess, kept only when its class file is there)
        let starts: Vec<Vec<(String, bool)>> = match &call.qualified {
            Some(q) => vec![vec![(q.clone(), false)]],
            None => self.candidates().into_iter().map(|c| vec![c]).collect(),
        };
        let mut queue: VecDeque<Step> = starts.into_iter().map(|c| (c, 0)).collect();
        let mut seen: HashSet<String> = HashSet::new();
        let mut seen_names: Vec<String> = Vec::new();
        let mut levels: Vec<Level> = Vec::new();
        let mut loose: Vec<(PathBuf, usize, String)> = Vec::new();
        let mut loose_depth = usize::MAX;
        // classes without source that declare the member, in walk order (nearest first)
        let mut missing: Vec<(Fetch, Option<ClassFile>, String, usize)> = Vec::new();
        while let Some((cands, depth)) = queue.pop_front() {
            if seen.len() >= MAX_CLASSES {
                break;
            }
            let Some((q, source)) = cands
                .iter()
                .find_map(|(q, g)| Some((q.clone(), self.locate(q, *g)?)))
            else {
                continue;
            };
            if !seen.insert(q.clone()) {
                continue; // a cycle, or a class reached twice
            }
            let class = class_path(&q);
            let simple = q.rsplit('.').next().unwrap_or(&q).to_string();
            seen_names.push(simple.clone());
            let path = match source {
                Source::Text(p) => p,
                Source::Missing(fetch, stub) => {
                    // its class file says whether it declares the member and what its
                    // supertypes are: only a class that declares it is worth a download (a
                    // guessed class is here only when its class file is)
                    let info = stub
                        .as_ref()
                        .and_then(|s| libsrc::class_bytes(&s.archive, &s.entry))
                        .and_then(|b| crate::classfile::parse(&b));
                    let declares = match &info {
                        Some(i) => declares(i, &call.member),
                        // no class file to tell: a sure receiver may still declare it; a name
                        // that may be the project's or the standard library's is not fetched
                        None => !call.fallback,
                    };
                    if declares {
                        missing.push((fetch, stub, simple, depth));
                    }
                    if let Some(i) = info
                        && depth < MAX_DEPTH
                    {
                        for s in i.supers {
                            queue.push_back((vec![(s, false)], depth + 1));
                        }
                    }
                    continue;
                }
            };
            let Some(text) = read_source(&path) else {
                continue;
            };
            let mut c = call.clone();
            c.class = simple.clone();
            let Members {
                offsets,
                exact: sure,
                score,
                worst,
            } = libsrc::find_member(&path, &text, &class, &c);
            let hits: Vec<(PathBuf, usize, String)> = offsets
                .into_iter()
                .map(|o| (path.clone(), o, line_at(&text, o)))
                .collect();
            if sure && !hits.is_empty() {
                levels.push(Level {
                    depth,
                    score,
                    worst,
                    hits,
                });
            } else if loose.is_empty() {
                loose = hits; // used only when no level fits exactly
                loose_depth = depth;
            }
            // supertypes may declare a better overload (javac weighs them all): walk on
            if depth < MAX_DEPTH {
                for sup in libsrc::supertypes(&text, &simple) {
                    let sup: Vec<(String, bool)> = sup
                        .into_iter()
                        .filter(|s| s.rsplit('.').next() != Some("Object"))
                        .map(|s| (s, false))
                        .collect();
                    if !sup.is_empty() {
                        queue.push_back((sup, depth + 1));
                    }
                }
            }
        }
        // the best fit, the nearest of equal ones (an override is nearer than what it overrides)
        let best = levels
            .iter()
            .map(|l| (l.score, std::cmp::Reverse(l.depth)))
            .max();
        // every known argument of the best fit its own type or nearly (a box): no farther
        // overload can fit better (one taken by a widening, `1` to `long`, or as an `Object`
        // can: a farther `set(int)` beats `set(long)`)
        let perfect = best.is_some_and(|(s, std::cmp::Reverse(d))| {
            levels
                .iter()
                .filter(|l| l.score == s && l.depth == d)
                .all(|l| l.worst > 50)
        });
        let exact: Vec<(PathBuf, usize, String)> = match best {
            Some((s, std::cmp::Reverse(d))) => levels
                .into_iter()
                .filter(|l| l.score == s && l.depth == d)
                .flat_map(|l| l.hits)
                .collect(),
            None => Vec::new(),
        };
        let exact_depth = best.map_or(usize::MAX, |(_, std::cmp::Reverse(d))| d);
        // its result is on disk already (an earlier session): running it again brings nothing;
        // its class is just not in it
        let state = |f: &Fetch| {
            self.base
                .blocked
                .get(&f.key())
                .cloned()
                // a download done this session whose result was deleted runs again
                .filter(|e| e.is_some() || libsrc::already_there(f))
                .or_else(|| libsrc::already_there(f).then_some(None))
        };
        let can_fetch = self.jump.downloads < MAX_JUMP_DOWNLOADS;
        let wanted: Vec<_> = missing
            .into_iter()
            .filter(|m| exact.is_empty() || m.3 <= exact_depth || !perfect)
            .collect();
        // the nearest: it declares the member (its class file says so), so it is the exact
        // declaration (an override); a farther one's source would be what it overrides, so when
        // it cannot be fetched its stub is shown, not a farther source
        if let Some((fetch, stub, class, missing_depth)) = wanted.into_iter().next() {
            let state = if can_fetch {
                state(&fetch)
            } else {
                // this jump has downloaded enough: as if it could not be had
                Some(state(&fetch).unwrap_or(None))
            };
            match state {
                None => return Looked::Fetch(fetch, self.jump.clone()),
                // the match is as near as the class without source (or nearer): it stands
                Some(_) if !exact.is_empty() && missing_depth >= exact_depth => {}
                Some(_) if self.fetch_only => return Looked::Nothing,
                // a loose fit no farther than the class that declares the member; a farther one
                // is another overload, so that class's stub is nearer the truth
                Some(_) if !loose.is_empty() && loose_depth <= missing_depth => {
                    return Looked::Found(loose);
                }
                Some(None) => {
                    let why = format!("{} has no source of {class}", fetch.label());
                    return self.stub(stub, &why, &class);
                }
                Some(Some(e)) => {
                    let why = format!("{} could not be downloaded ({e})", fetch.label());
                    return self.stub(stub, &why, &class);
                }
            }
        }
        if !exact.is_empty() {
            return if self.fetch_only {
                Looked::Nothing
            } else {
                Looked::Found(exact)
            };
        }
        // not a member: an extension function of the class, a supertype or a Kotlin twin
        let mut receivers = vec![call.class.clone()];
        receivers.extend(seen_names.iter().cloned());
        receivers.extend(
            libsrc::kotlin_supers(&call.class)
                .iter()
                .map(|s| s.to_string()),
        );
        let why = if seen.is_empty() {
            format!(
                "`{}.{}`: no source of {} in the Android SDK or the project's libraries",
                call.class, call.member, call.class
            )
        } else {
            format!(
                "`{}` is not a member of {} or its supertypes, nor a library extension of them",
                call.member, call.class
            )
        };
        match self.extensions(&receivers, Some(&why)) {
            Looked::NotFound(..) if !loose.is_empty() && !self.fetch_only => Looked::Found(loose),
            // no library class of that name at all (a typealias, a generated or unindexed project
            // class): the name search, as before
            // an Android class with no SDK to read it from: say so, never a project declaration
            // that only shares the name (the bug this lookup fixes)
            Looked::NotFound(..)
                if seen.is_empty()
                    && self.may_be_platform()
                    && (self.base.sdk.is_none() || self.base.api.is_none()) =>
            {
                let why = match &self.base.sdk {
                    None => "No Android SDK found (set ANDROID_HOME or open the SDK in Android Studio once)".to_string(),
                    Some(_) => "The project's compileSdk was not found in its build files".to_string(),
                };
                // no call: the name search must not run (the library could not be asked)
                Looked::NotFound(format!("`{}.{}`: {why}", call.class, call.member), None)
            }
            // the libraries are still being read: it may be one of theirs, not the project's
            Looked::NotFound(_, Some(_)) if seen.is_empty() && self.base.libs_loading => {
                Looked::NotFound(
                    format!(
                        "`{}.{}`: the project's libraries are still being read; try again in a moment",
                        call.class, call.member
                    ),
                    None,
                )
            }
            // a platform class (android.x.Y) absent from the SDK (newer than the compile SDK):
            // never a project function of the name
            Looked::NotFound(w, Some(_)) if seen.is_empty() && self.may_be_platform() => {
                Looked::NotFound(w, None)
            }
            // an imported class of another (library) package, just not indexed (the Gradle cache
            // not synced): never a project function of the name
            Looked::NotFound(w, Some(_))
                if seen.is_empty()
                    && call
                        .qualified
                        .as_deref()
                        .is_some_and(|q| !same_root(q, &self.jump.package)) =>
            {
                Looked::NotFound(w, None)
            }
            Looked::NotFound(w, Some((mut c, from))) if seen.is_empty() && !c.builtin => {
                c.fallback = true;
                Looked::NotFound(w, Some((c, from)))
            }
            Looked::Fetch(f, j) => Looked::Fetch(f, j),
            _ if self.fetch_only => Looked::Nothing,
            other => other,
        }
    }

    fn run_chain(&self) -> Looked {
        let call = &self.jump.call;
        match self.chain_link(call, false) {
            Ok(reads) if !reads.is_empty() && !matches!(reads.as_slice(), [r]
                if matches!(r.members.as_slice(), [m] if !m.visible || m.arity != call.args.as_ref().map(Vec::len))) => return Looked::Chain(reads),
            Err(fetch) => return Looked::Fetch(fetch, self.jump.clone()),
            _ => {}
        }
        Looked::NotFound(
            format!("`{}`: the library return chain is unresolved", call.member),
            Some((LibCall { fallback: true, via: None, ..call.clone() }, self.jump.from.clone())),
        )
    }

    fn chain_package_in_scope(&self, p: &str, call: &LibCall) -> bool {
        p == self.jump.package || call.stars.iter().any(|star| star == p)
            || matches!(p, "kotlin" | "kotlin.collections" | "kotlin.ranges" | "kotlin.sequences" |
                "kotlin.text" | "kotlin.io" | "kotlin.comparisons" | "kotlin.annotation" | "java.lang")
    }

    fn chain_link(&self, call: &LibCall, intermediate: bool) -> Result<Vec<ChainRead>, Fetch> {
        if call.fallback || matches!(call.member.as_str(),
            "equals" | "hashCode" | "toString" | "getClass" | "javaClass" |
            "clone" | "finalize" | "notify" | "notifyAll" | "wait")
            || !call.java && (matches!(call.member.as_str(),
                "to" | "let" | "also" | "apply" | "run" | "with" | "takeIf" | "takeUnless" | "use" |
                "plus" | "minus" | "times" | "div" | "rem" | "contains" | "get" | "set" | "compareTo" |
                "invoke" | "iterator" | "map" | "filter" | "fold" | "reduce" | "first" | "last" |
                "isEmpty" | "isNotEmpty" | "count" | "joinToString" | "listOf" | "setOf" | "mapOf" |
                "arrayOf" | "sequenceOf" | "require" | "check" | "requireNotNull" | "checkNotNull" |
                "print" | "println" | "error" | "repeat" | "sorted" | "asSequence" | "toList" | "toSet")
                || call.top_level.is_none() && self.base.libs.competing_packages(&call.member)
                    .any(|p| self.chain_package_in_scope(p, call))
                || self.base.libs.named(&call.member).any(|s| !s.kind.is_type()
                    && self.chain_package_in_scope(&s.package, call)
                    && call.top_level.as_ref().is_none_or(|q| s.qualified() != *q)))
        {
            return Ok(Vec::new());
        }
        if let Some(target) = &call.top_level {
            return Ok(self.chain_function(call, target)?.into_iter().collect());
        }
        let receiver = if let Some(inner) = &call.via {
            let reads = self.chain_link(inner, true)?;
            let [ChainRead { members, .. }] = reads.as_slice() else { return Ok(Vec::new()) };
            let [member] = members.as_slice() else { return Ok(Vec::new()) };
            if member.arity != inner.args.as_ref().map(Vec::len) { return Ok(Vec::new()) }
            member.returns.clone()
        } else {
            call.qualified.clone()
        };
        let mut queue: VecDeque<_> = receiver.into_iter().collect();
        if !queue.is_empty() {
            queue.push_back("java.lang.Object".into());
        }
        let mut seen = HashSet::new();
        let mut reads = Vec::new();
        while let Some(q) = queue.pop_front() {
            if !seen.insert(q.clone()) {
                continue;
            }
            if seen.len() > MAX_CLASSES {
                return Ok(Vec::new());
            }
            if !call.java && self.base.libs.competing_packages(&format!("?{q}"))
                .any(|p| self.chain_package_in_scope(p, call))
            {
                return Ok(Vec::new());
            }
            match q.as_str() {
                "java.lang.Enum" | "kotlin.Enum" if libsrc::enum_member(&call.member) => return Ok(Vec::new()),
                "java.lang.Object" | "kotlin.Any" | "java.lang.Record" | "java.lang.Enum" | "kotlin.Enum" => continue,
                _ => {}
            }
            let Some(source) = self.chain_class(&q) else { return Ok(Vec::new()) };
            let (read, supers) = match source {
                Source::Text(path) => {
                    let Some(text) = read_source(&path) else { return Ok(Vec::new()) };
                    let Some(members) = libsrc::chain_members(&path, &text, Some(&q), call, &self.base.libs) else {
                        return Ok(Vec::new());
                    };
                    let artifact = self.class_symbol(&q).map(|(s, _)| &*s.artifact);
                    let Some((_, info)) = self.chain_binary(&q, artifact) else { return Ok(Vec::new()) };
                    if call.args.is_some() && (info.methods.iter().filter(|(name, _, _)| name == &call.member).count() != members.len()
                        || info.fields.iter().any(|(name, _)| name == &call.member)
                        || intermediate && members.iter().any(|m| !m.matches_binary(&info, &call.member, false)))
                    {
                        return Ok(Vec::new());
                    }
                    (ChainRead { path, text, members, stub: false }, info.supers)
                }
                Source::Missing(fetch, _) => {
                    if self.chain_can_fetch(&fetch) {
                        return Err(fetch);
                    }
                    let artifact = self.class_symbol(&q).map(|(s, _)| &*s.artifact);
                    let Some((archive, info)) = self.chain_binary(&q, artifact)
                        .filter(|(_, c)| !c.kotlin && !c.generic)
                    else { return Ok(Vec::new()) };
                    if info.fields.iter().any(|(name, _)| *name == call.member) {
                        return Ok(Vec::new());
                    }
                    let (text, members) = libsrc::chain_stub(&info, libsrc::STUB_NOTE, call);
                    let path = PathBuf::from(format!("{}!/{}.java (return chain)", archive.display(), q.replace('.', "/")));
                    (ChainRead { path, text, members, stub: true }, info.supers)
                }
            };
            if !read.members.is_empty() {
                reads.push(read);
            }
            queue.extend(supers);
        }
        Ok(reads)
    }

    fn chain_class(&self, class: &str) -> Option<Source> {
        let uncertain = outers(class).into_iter().find_map(|q| {
            let mut candidates = self.base.libs.named(q.rsplit('.').next()?)
                .filter(|s| s.kind.is_type() && s.qualified() == q);
            let first = candidates.next()?;
            Some(first.kind == crate::kotlin::Kind::TypeAlias || candidates.next().is_some() || self.base.libs.ambiguous(&q))
        });
        if uncertain == Some(true) { None } else { self.locate(class, false) }
    }

    fn chain_binary(&self, class: &str, artifact: Option<&str>) -> Option<(PathBuf, crate::classfile::ClassInfo)> {
        let sdk = libsrc::is_platform(class).then(|| {
            let sdk = self.base.sdk.as_ref()?;
            let api = self.base.api?;
            Some(sdk.join(format!("platforms/android-{api}/android.jar")))
        }).flatten();
        let entry = libsrc::class_entry(class);
        let mut archives = sdk.iter().map(PathBuf::as_path)
            .chain(artifact.into_iter().flat_map(|a| self.base.libs.archives(a)))
            .filter(|p| libsrc::has_class(p, &entry));
        let archive = archives.next()?;
        if archives.next().is_some() { return None }
        let info = crate::classfile::parse_chain(&libsrc::class_bytes(archive, &entry)?)?;
        (info.name.replace(['/', '$'], ".") == class).then(|| (archive.to_path_buf(), info))
    }

    fn chain_can_fetch(&self, fetch: &Fetch) -> bool {
        self.jump.downloads < MAX_JUMP_DOWNLOADS
            && !self.base.blocked.contains_key(&fetch.key()) && !libsrc::already_there(fetch)
    }

    fn chain_function(&self, call: &LibCall, target: &str) -> Result<Option<ChainRead>, Fetch> {
        let head = target.split('.').next().unwrap_or("");
        if self.base.libs.named(head).any(|s| self.chain_package_in_scope(&s.package, call)) {
            return Ok(None);
        }
        let mut candidates = self.base.libs.named(&call.member)
            .filter(|s| !s.kind.is_type() && s.qualified() == target);
        let Some(s) = candidates.next() else { return Ok(None) };
        if candidates.next().is_some() || self.base.libs.ambiguous(target) {
            return Ok(None);
        }
        let source = if s.archive.to_str().is_some_and(|p| p.ends_with("-sources.jar")) {
            Some(s.archive.to_path_buf())
        } else {
            libsrc::cached_sources_jar(&s.artifact).filter(|p| p.is_file())
        };
        let Some(jar) = source else {
            let fetch = Fetch::Maven { coords: s.artifact.to_string(), repos: self.repos() };
            return if self.chain_can_fetch(&fetch) { Err(fetch) } else { Ok(None) };
        };
        let package = target.rsplit_once('.').map_or("", |(p, _)| p);
        let mut hit = None;
        let Some(entries) = libsrc::fun_entries(&jar, package, None) else { return Ok(None) };
        for entry in entries {
            let path = PathBuf::from(format!("{}!/{entry}", jar.display()));
            let Some(text) = read_source(&path) else { return Ok(None) };
            let Some(members) = libsrc::chain_members(&path, &text, None, call, &self.base.libs) else {
                return Ok(None);
            };
            match members.len() {
                0 => continue,
                1 if hit.is_none() => {
                    let Some(stem) = Path::new(&entry).file_stem().and_then(|s| s.to_str()) else { return Ok(None) };
                    let facade = format!("{package}.{stem}Kt").trim_start_matches('.').to_string();
                    if !self.chain_binary(&facade, Some(&s.artifact)).is_some_and(|(_, info)| {
                        info.statics.iter().filter(|(n, _)| n == &call.member).count() == 1
                            && members[0].matches_binary(&info, &call.member, true)
                    }) {
                        return Ok(None);
                    }
                    hit = Some(ChainRead { path, text, members, stub: false });
                }
                _ => return Ok(None),
            }
        }
        Ok(hit)
    }

    /// The library's extension functions `fun Receiver.member` for one of `receivers`, read from
    /// the sources of the library functions of that name (the ones the file imports first);
    /// ranked by the arguments. A function whose library's sources are missing is downloaded.
    fn extensions(&self, receivers: &[String], why: Option<&str>) -> Looked {
        let call = &self.jump.call;
        let mut found = Vec::new();
        let mut binary: Vec<String> = Vec::new();
        let mut fetch: Option<Fetch> = None;
        // the functions the file imports by name first, then the others
        let mut syms: Vec<&crate::libs::LibSym> = self
            .base
            .libs
            .named(&call.member)
            .filter(|s| !s.kind.is_type())
            .collect();
        // only those in scope when any is (imported by name or by a star): an unrelated
        // library's function of the same name is not a second answer, nor in the way of the
        // imported one's download
        let in_scope = |s: &crate::libs::LibSym| {
            self.jump.imports.contains(&s.qualified())
                || call.stars.iter().any(|p| **p == *s.package)
        };
        if syms.iter().any(|s| in_scope(s)) {
            syms.retain(|s| in_scope(s));
        }
        for s in syms.into_iter().take(MAX_EXTENSION_FILES) {
            // its source: in the Gradle cache's sources jar, else in a downloaded one (a
            // function's file is found by what it declares: `Ext.kt` holds `ExtKt`'s functions)
            let paths: Vec<PathBuf> = match s.source_path() {
                Some(p) => vec![p],
                None => libsrc::cached_sources_jar(&s.artifact)
                    .filter(|j| j.is_file())
                    .map(|jar| {
                        libsrc::fun_entries(&jar, &s.package, Some(&call.member)).unwrap_or_default()
                            .into_iter()
                            .map(|e| PathBuf::from(format!("{}!/{e}", jar.display())))
                            .collect()
                    })
                    .unwrap_or_default(),
            };
            if paths.is_empty() {
                let f = Fetch::Maven {
                    coords: s.artifact.to_string(),
                    repos: self.repos(),
                };
                // one download for an extension per jump: the class file cannot tell which
                // receiver a function takes, so no chain through every library of that name
                if fetch.is_none()
                    && self.jump.downloads == 0
                    && !self.base.blocked.contains_key(&f.key())
                    && !libsrc::already_there(&f)
                {
                    fetch = Some(f);
                }
                binary.push(format!("{} ({})", s.qualified(), s.artifact));
                continue;
            }
            for path in paths {
                if found.iter().any(|(p, _, _)| *p == path) {
                    continue; // one file holds several functions of the name
                }
                let Some(text) = read_source(&path) else {
                    continue;
                };
                let m = libsrc::find_extension(&path, &text, receivers, call);
                found.extend(
                    m.offsets
                        .into_iter()
                        .map(|o| (path.clone(), o, line_at(&text, o))),
                );
            }
        }
        if !found.is_empty() {
            return Looked::Found(found);
        }
        if let Some(f) = fetch {
            return Looked::Fetch(f, self.jump.clone());
        }
        let mut msg = why.map(String::from).unwrap_or_else(|| {
            format!(
                "`{}` on Kotlin's {}: a standard library function whose source is not here",
                call.member, call.class
            )
        });
        if !binary.is_empty() {
            msg.push_str(&format!(
                "; library functions of that name without source: {}",
                binary.join(", ")
            ));
        }
        Looked::NotFound(msg, Some((self.jump.call.clone(), self.jump.from.clone())))
    }

    /// A library argument (known by its name only) gets its supertypes from its source, so a
    /// library class passed for a `Context` parameter is taken by it.
    fn widen_args(&mut self) {
        let Some(args) = self.jump.call.args.clone() else {
            return;
        };
        let mut out = Vec::with_capacity(args.len());
        for a in args {
            let simple_lib = a.len() == 1
                && a[0].starts_with(char::is_uppercase)
                && libsrc::kotlin_supers(&a[0]).is_empty()
                && !matches!(
                    a[0].as_str(),
                    "String" | "Boolean" | "Char" | "Unit" | "Any"
                );
            if !simple_lib {
                out.push(a);
                continue;
            }
            let mut names = a.clone();
            let mut queue: VecDeque<(Vec<String>, usize)> = VecDeque::new();
            let first: Vec<String> = self
                .jump
                .imports
                .iter()
                .filter(|i| i.rsplit('.').next() == Some(a[0].as_str()))
                .cloned()
                .chain([format!("java.lang.{}", a[0])])
                .collect();
            queue.push_back((first, 0));
            let mut seen = HashSet::new();
            while let Some((cands, depth)) = queue.pop_front() {
                if depth > 4 || seen.len() > 12 {
                    break;
                }
                let Some((q, source)) = cands
                    .iter()
                    .find_map(|q| Some((q.clone(), self.locate(q, false)?)))
                else {
                    continue;
                };
                if !seen.insert(q.clone()) {
                    continue;
                }
                let class = q.rsplit('.').next().unwrap_or(&q).to_string();
                // the supertypes from its source, else from its class file
                let sups: Vec<Vec<String>> = match source {
                    Source::Text(path) => match read_source(&path) {
                        Some(text) => libsrc::supertypes(&text, &class),
                        None => Vec::new(),
                    },
                    Source::Missing(_, stub) => stub
                        .and_then(|s| libsrc::class_bytes(&s.archive, &s.entry))
                        .and_then(|b| crate::classfile::parse(&b))
                        .map(|i| i.supers.into_iter().map(|s| vec![s]).collect())
                        .unwrap_or_default(),
                };
                for sup in sups {
                    if let Some(n) = sup.first().and_then(|s| s.rsplit('.').next())
                        && !names.iter().any(|x| x == n)
                    {
                        names.push(n.to_string());
                    }
                    queue.push_back((sup, depth + 1));
                }
            }
            out.push(names);
        }
        self.jump.call.args = Some(out);
    }

    /// The project's repositories (its build files are read once per lookup).
    fn repos(&self) -> Vec<String> {
        self.base
            .repos
            .get_or_init(|| libsrc::repos(&self.base.root))
            .clone()
    }

    /// The receiver may be an Android or Java platform class: imported from one by name or by a
    /// star (`android.location.*`), or a common `java.lang` class.
    fn may_be_platform(&self) -> bool {
        let call = &self.jump.call;
        match &call.qualified {
            Some(q) => libsrc::is_platform(q),
            None => {
                call.stars
                    .iter()
                    .any(|s| libsrc::is_platform(&format!("{s}.X")))
                    || JAVA_LANG.contains(&call.class.as_str())
            }
        }
    }

    /// The classes a receiver known only by its simple name may be, with whether each is a guess
    /// that must be checked: nested in a class the file imports (`Locator.Spot` read as `Spot`),
    /// the `*` imports, `java.lang`, then library classes of that name.
    fn candidates(&self) -> Vec<(String, bool)> {
        let call = &self.jump.call;
        let mut out: Vec<(String, bool)> = self
            .jump
            .imports
            .iter()
            .filter(|i| {
                i.rsplit('.')
                    .next()
                    .is_some_and(|s| s.starts_with(char::is_uppercase))
            })
            .map(|i| (format!("{i}.{}", call.class), true))
            .collect();
        out.extend(
            call.stars
                .iter()
                .map(|s| (format!("{s}.{}", call.class), false)),
        );
        out.push((format!("java.lang.{}", call.class), false));
        out.extend(
            self.base
                .libs
                .named(&call.class)
                .filter(|s| s.kind.is_type())
                .map(|s| (s.qualified(), false)),
        );
        let mut seen = HashSet::new();
        out.retain(|(q, _)| seen.insert(q.clone()));
        out
    }

    /// Where the source of class `q` is, or the download it needs; None when `q` is no such class
    /// (a guess whose class file is not there, a name no SDK or library has).
    fn locate(&self, q: &str, guess: bool) -> Option<Source> {
        if libsrc::is_platform(q)
            && let (Some(sdk), Some(api)) = (self.base.sdk.clone(), self.base.api)
        {
            let jar = sdk.join(format!("platforms/android-{api}/android.jar"));
            let entry = libsrc::class_entry(q);
            // without the platform installed, the package says it is an SDK class
            let in_jar = || !jar.is_file() || libsrc::has_class(&jar, &entry);
            if !(guess && !in_jar()) {
                if let Some(path) = libsrc::sdk_source(&sdk, api, q) {
                    return Some(Source::Text(path));
                }
                if in_jar() {
                    let stub = jar.is_file().then(|| ClassFile {
                        archive: jar,
                        entry,
                        qualified: q.to_string(),
                    });
                    return Some(Source::Missing(Fetch::Sdk { sdk, api }, stub));
                }
            }
            // not an SDK class (javax.inject, android.support…): maybe a library one
        }
        // the class, or for a nested class its outer class (whose file holds it)
        let (s, outer) = self.class_symbol(q)?;
        let entry = libsrc::class_entry(q);
        if guess && !libsrc::has_class(&s.archive, &entry) {
            return None;
        }
        if let Some(src) = s.source_path() {
            return Some(Source::Text(src));
        }
        if let Some(cached) = libsrc::cached_sources_jar(&s.artifact).filter(|j| j.is_file())
            && let Some(e) = libsrc::jar_entry(&cached, &outer)
        {
            return Some(Source::Text(PathBuf::from(format!(
                "{}!/{e}",
                cached.display()
            ))));
        }
        let stub = ClassFile {
            archive: s.archive.to_path_buf(),
            entry,
            qualified: q.to_string(),
        };
        let fetch = Fetch::Maven {
            coords: s.artifact.to_string(),
            repos: self.repos(),
        };
        Some(Source::Missing(fetch, Some(stub)))
    }

    fn class_symbol(&self, q: &str) -> Option<(&crate::libs::LibSym, String)> {
        outers(q).into_iter().find_map(|o| {
            let s = self.base.libs.named(o.rsplit('.').next()?)
                .find(|s| s.kind.is_type() && s.qualified() == o)?;
            Some((s, o))
        })
    }

    /// The class without source as a stub of its public and protected members, from its class
    /// file (in a jar or an `.aar`), at the member the call means when it can tell.
    fn stub(&self, stub: Option<ClassFile>, why: &str, class: &str) -> Looked {
        let made = stub.as_ref().and_then(|s| {
            let bytes = libsrc::class_bytes(&s.archive, &s.entry)?;
            Some((s, libsrc::stub(&bytes, libsrc::STUB_NOTE)?))
        });
        let Some((s, text)) = made else {
            return Looked::NotFound(
                format!("{why}; no class file to show either"),
                Some((self.jump.call.clone(), self.jump.from.clone())),
            );
        };
        let path = PathBuf::from(format!(
            "{}!/{}.java (no source)",
            s.archive.display(),
            s.qualified.replace('.', "/")
        ));
        let mut c = self.jump.call.clone();
        c.class = class.to_string();
        let at = libsrc::find_member(Path::new("Stub.java"), &text, class, &c)
            .offsets
            .first()
            .copied();
        Looked::Stub(path, text, at, why.to_string())
    }
}

/// [`App::open_class_stub`]'s worker: the stub at the class, or at the function's first overload.
/// `archives` are all that list the name (the index keeps one of them): a function whose facade
/// differs between them opens nothing, as the call's arguments would have to choose.
fn class_stub(archives: &[PathBuf], package: &str, name: &str, is_type: bool) -> Looked {
    let found = if is_type {
        // the index lists no nested class, so the class file is the package's folder and the name
        let entry = format!("{}{name}.class", package.replace('.', "/") + if package.is_empty() { "" } else { "/" });
        archives.iter().find_map(|a| Some((a, entry.clone(), libsrc::class_bytes(a, &entry)?)))
    } else {
        let fits: Vec<(&PathBuf, String, Vec<u8>)> = archives
            .iter()
            .filter_map(|a| libsrc::facade_with(a, package, name).map(|(e, b)| (a, e, b)))
            .collect();
        match fits.first() {
            Some((_, e, _)) if fits.iter().all(|f| f.1 == *e) => fits.into_iter().next(),
            _ => None,
        }
    };
    let why = format!("`{name}`: no sources downloaded; signatures from the class file");
    let Some((archive, entry, text)) = found.and_then(|(a, e, b)| Some((a, e, libsrc::stub(&b, libsrc::STUB_NOTE)?))) else {
        return Looked::NotFound(format!("`{name}`: no sources downloaded, and no one class file to show"), None);
    };
    let path = PathBuf::from(format!(
        "{}!/{}.java (no source)",
        archive.display(),
        entry.trim_end_matches(".class")
    ));
    let at = if is_type {
        libsrc::class_offset(&text, name)
    } else {
        // a static JVM method (a top-level function): `Box(` or mangled `Box-xyz(`
        text.match_indices(name).map(|(o, _)| o).find(|&o| {
            let line = &text[text[..o].rfind('\n').map_or(0, |n| n + 1)..o];
            line.ends_with(' ') && line.contains("static ") && text[o + name.len()..].starts_with(['(', '-'])
        })
    };
    Looked::Stub(path, text, at, why)
}

/// A source file's text (a file, or `jar!/entry`), up to 16 MB.
fn read_source(path: &Path) -> Option<String> {
    if crate::libs::is_archive_path(path) {
        return crate::libs::read_entry(path).filter(|t| t.len() as u64 <= MAX_SOURCE);
    }
    if std::fs::metadata(path).ok()?.len() > MAX_SOURCE {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// A source bigger than this is not read.
const MAX_SOURCE: u64 = crate::libs::MAX_ENTRY;

/// `a.b.Outer.Inner` and then `a.b.Outer`: the class and the classes it is nested in.
fn outers(q: &str) -> Vec<String> {
    let parts: Vec<&str> = q.split('.').collect();
    (1..=parts.len())
        .rev()
        .map(|n| parts[..n].join("."))
        .take_while(|s| {
            s.rsplit('.')
                .next()
                .is_some_and(|x| x.starts_with(char::is_uppercase))
        })
        .collect()
}

fn line_at(text: &str, at: usize) -> String {
    let s = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let e = text[at..].find('\n').map_or(text.len(), |i| at + i);
    text[s..e].trim().to_string()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_nested_class_and_the_classes_around_it() {
        assert_eq!(
            super::outers("androidx.core.app.NotificationCompat.Builder"),
            [
                "androidx.core.app.NotificationCompat.Builder",
                "androidx.core.app.NotificationCompat"
            ]
        );
        assert_eq!(super::outers("a.B"), ["a.B"]);
        assert_eq!(super::class_path("a.b.Outer.Builder"), "Outer.Builder");
    }

    #[test]
    fn a_kotlin_function_with_an_inline_class_parameter_is_declared_by_its_mangled_name() {
        let info = crate::classfile::ClassInfo {
            name: "a/Box".into(),
            public: true,
            kind: crate::classfile::ClassKind::Class,
            statics: Vec::new(),
            methods: vec![("setSize-0680j_4".into(), "(F)V".into(), 1)],
            kotlin: false,
            extension_names: None,
            generic: false,
            uncertain_returns: Vec::new(),
            fields: Vec::new(),
            supers: Vec::new(),
        };
        assert!(super::declares(&info, "setSize"));
        assert!(!super::declares(&info, "set"));
    }
}
