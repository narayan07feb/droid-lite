//! Project-wide symbol index: declarations of every Kotlin/Java file, fuzzy search, definitions, completion.

use crate::kotlin::{Atom, Decl, FileSyms, Kind, scan_file};
use crate::project::is_code;
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Default)]
pub struct Index {
    /// Each file's symbols, shared with the tab that read them (no copy per typing pause).
    pub files: HashMap<PathBuf, Arc<FileSyms>>,
    /// Each name's declarations (file and place in its list), so a lookup never scans a file's
    /// other declarations (lenses of a file with 20k declarations look up each one).
    by_name: HashMap<String, Vec<(Arc<Path>, u32)>>,
    /// Files with a class that names each supertype, for "implemented by" lookups.
    subtypes: HashMap<String, Vec<Arc<Path>>>,
    /// One shared copy of each file's path for the maps above (a copy per name cost ~20 MB on a
    /// 12k-file project), sorted, so the files under a folder are one range.
    shared: BTreeMap<PathBuf, Arc<Path>>,
    /// Bumped on every change, so callers can cache results.
    pub generation: u64,
    /// The latest changed files with the generation each change made, so a cached result can
    /// tell whether a file it depends on changed (bounded; older changes are only counted).
    changes: std::collections::VecDeque<(u64, Arc<Path>)>,
    /// Generations up to this one belong to an index this one replaced (another project, or the
    /// same one read again): nothing changed since then can be told.
    floor: u64,
    /// Counts the indexes [`Shared::set`] put in: a file read again for one never goes into
    /// the next.
    epoch: u64,
    /// Files a failed change took out ([`Index::take_out`]): it may have left entries of them
    /// under any name, dropped when the file goes back in or the name maps are rebuilt.
    stray: std::collections::HashSet<PathBuf>,
}

/// How many file changes the index remembers.
const CHANGES_KEPT: usize = 2048;

/// The index shared by the editor and the one background worker. The worker reads it a short
/// chunk at a time; the editor never waits for it: its changes queue up and are applied by the
/// next [`Shared::flush`] that finds the index free (the editor's next frame, or the worker
/// before its next chunk). A poisoned lock still holds a usable index.
#[derive(Clone, Default)]
pub struct Shared {
    index: Arc<std::sync::RwLock<Index>>,
    queue: Arc<std::sync::Mutex<Vec<Change>>>,
    /// Files a failed change took out, to read again from disk on the worker ([`Shared::rescan`]),
    /// each with the index it was taken out of ([`Index::epoch`]): one of an index
    /// [`Shared::set`] replaced since is not put into the new one.
    rescan: Arc<std::sync::Mutex<Vec<(u64, PathBuf)>>>,
    /// A failed change may have left names without their file: the name maps are rebuilt from
    /// the files on the worker ([`Shared::rescan`]), never under the lock on the editor's thread.
    repair: Arc<std::sync::atomic::AtomicBool>,
    /// When that rebuild may start: after one lost to a newer change (typing) or failed, it waits
    /// instead of starting a full rebuild every frame.
    repair_wait: Arc<std::sync::Mutex<RepairWait>>,
    /// Asks the editor for a frame ([`Shared::on_wake`]): this thread cannot apply the queued
    /// changes at the editor's priority, its next frame does.
    wake: Arc<std::sync::Mutex<Option<Wake>>>,
}

/// What [`Shared::on_wake`] calls.
type Wake = Box<dyn Fn() + Send>;

/// The pause before a rebuild of the name maps after one that lost or failed
/// ([`Shared::repair`]); it doubles with each loss in a row, up to 16 times.
const REPAIR_PAUSE: std::time::Duration = std::time::Duration::from_millis(500);

/// The time the repair pause counts from: the clock a test set on its thread
/// ([`test_hooks::CLOCK`]), else the real one.
fn now() -> std::time::Instant {
    #[cfg(test)]
    if let Some(t) = test_hooks::CLOCK.get() {
        return t;
    }
    std::time::Instant::now()
}

/// When the next rebuild of the name maps may start.
#[derive(Default)]
struct RepairWait {
    not_before: Option<std::time::Instant>,
    /// Rebuilds in a row a newer change made useless.
    lost: u32,
    /// The last rebuild failed: it is tried once more, then left (lookups skip names without
    /// their file).
    failed: bool,
}

/// What a change changes, which says what to do when it fails halfway.
enum Of {
    /// Anything: the index's name maps are rebuilt from its files.
    Any,
    /// One file: it is taken out and read again from disk.
    File(PathBuf),
    /// That reading again: the file is taken out (no second try).
    Rescan(PathBuf),
}

type Change = (Of, Box<dyn FnOnce(&mut Index) + Send>);

impl Shared {
    pub fn read(&self) -> std::sync::RwLockReadGuard<'_, Index> {
        self.index.read().unwrap_or_else(|e| e.into_inner())
    }
    /// Queues a change and applies it now when nothing reads the index.
    pub fn change(&self, f: impl FnOnce(&mut Index) + Send + 'static) {
        self.queue(Of::Any, Box::new(f));
    }
    fn queue(&self, of: Of, f: Box<dyn FnOnce(&mut Index) + Send>) {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((of, f));
        self.flush();
    }
    /// A file's text changed: its symbols are read here, before queueing, so the index's lock
    /// is held only to put them in.
    pub fn update(&self, path: &Path, text: &str) {
        if is_code(path) {
            self.put(path.to_path_buf(), scan_file(path, text));
        }
    }
    /// [`Shared::update`] with the symbols already read (a tab read them for its own use).
    pub fn put(&self, path: PathBuf, syms: impl Into<Arc<FileSyms>>) {
        let syms = syms.into();
        if is_code(&path) {
            let of = Of::File(path.clone());
            self.queue(of, Box::new(move |i| i.insert_scanned(path, syms)));
        }
    }
    /// A file is gone (deleted, or moved away).
    pub fn remove(&self, path: PathBuf) {
        let of = Of::File(path.clone());
        self.queue(of, Box::new(move |i| i.remove(&path)));
    }
    /// Applies the queued changes if the index is free; returns whether none are left. The
    /// queue is let go before they run: queueing another never waits for them. A change that
    /// panics is logged and skipped; the ones after it still go in. The file a change of one
    /// file left half done is taken out, and the worker reads it again from disk; names any
    /// failed change left without their file are dropped when the worker rebuilds the name maps.
    pub fn flush(&self) -> bool {
        if self
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            return true;
        }
        // the editor may wait on this lock: its holder runs at the editor's priority, taken
        // before the queue's lock so queueing never waits for it
        let Some(_boost) = Boost::start() else {
            // the editor's next frame applies them
            if let Some(wake) = &*self.wake.lock().unwrap_or_else(|e| e.into_inner()) {
                wake();
            }
            return false;
        };
        let mut index = match self.index.try_write() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return false,
        };
        let changes = std::mem::take(&mut *self.queue.lock().unwrap_or_else(|e| e.into_inner()));
        let mut again = Vec::new();
        for (of, f) in changes {
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut index)));
            if ran.is_ok() {
                continue;
            }
            eprintln!("droid-lite: an index change failed; the others go on");
            // the file out with its names; the name maps are rebuilt on the worker
            if let Of::File(p) | Of::Rescan(p) = &of {
                index.take_out(p);
            }
            index.floor = index.generation;
            index.changes.clear();
            self.repair.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Of::File(p) = of {
                again.push((index.epoch, p));
            }
        }
        drop(index);
        if !again.is_empty() {
            self.rescan
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append(&mut again);
        }
        true
    }
    /// Calls `wake` when a thread that cannot apply the queued changes leaves them for the
    /// editor (Linux: a worker below the editor's priority cannot raise it again).
    pub fn on_wake(&self, wake: impl Fn() + Send + 'static) {
        *self.wake.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(wake));
    }
    /// Whether the worker has files to read again or name maps to rebuild now
    /// ([`Shared::rescan`]).
    pub fn rescan_due(&self) -> bool {
        (self.repair.load(std::sync::atomic::Ordering::SeqCst) && self.repair_wait().is_none())
            || !self
                .rescan
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
    }
    /// How long a rebuild of the name maps that is due waits yet, after one that lost or failed.
    pub fn repair_wait(&self) -> Option<std::time::Duration> {
        if !self.repair.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        let w = self.repair_wait.lock().unwrap_or_else(|e| e.into_inner());
        w.not_before?.checked_duration_since(now())
    }
    /// Ends the wait before the next rebuild of the name maps (tests: no sleeping).
    #[cfg(test)]
    pub fn skip_repair_wait(&self) {
        self.repair_wait
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .not_before = None;
    }
    /// On the worker, never the editor's thread: reads the files a failed change took out again
    /// from disk and puts each back (unless a newer change put it in meanwhile, or another index
    /// replaced that one), then rebuilds the name maps a failed change may have broken.
    pub fn rescan(&self) {
        let files = std::mem::take(&mut *self.rescan.lock().unwrap_or_else(|e| e.into_inner()));
        let read: Vec<_> = files
            .into_iter()
            .filter_map(|(epoch, p)| {
                let text = std::fs::read_to_string(&p).ok()?;
                let syms = std::panic::catch_unwind(|| scan_file(&p, &text)).ok()?;
                Some((epoch, p, syms))
            })
            .collect();
        #[cfg(test)]
        if let Some(f) = test_hooks::WHILE_READING_AGAIN.take() {
            f();
        }
        for (epoch, p, syms) in read {
            let of = Of::Rescan(p.clone());
            self.queue(
                of,
                Box::new(move |i| {
                    if i.epoch == epoch && !i.files.contains_key(&p) {
                        i.insert_scanned(p, syms);
                    }
                }),
            );
        }
        self.repair();
    }
    /// Rebuilds the name maps from the files, off the lock; they go in only when nothing
    /// changed the index meanwhile (else they are rebuilt again after a pause, longer with each
    /// loss in a row). A rebuild that fails keeps the maps the index has and is tried once more
    /// after a pause.
    fn repair(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        if self.repair_wait().is_some() || !self.repair.swap(false, SeqCst) {
            return;
        }
        self.flush();
        let (files, generation, epoch) = {
            let i = self.read();
            (i.files.clone(), i.generation, i.epoch)
        };
        #[cfg(test)]
        if let Some(f) = test_hooks::WHILE_REBUILDING.take() {
            f();
        }
        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut n = Index::default();
            for (p, f) in files {
                n.insert_scanned(p, f);
            }
            n
        }));
        let Ok(n) = built else {
            let mut w = self.repair_wait.lock().unwrap_or_else(|e| e.into_inner());
            if w.failed {
                eprintln!(
                    "droid-lite: the index's names could not be rebuilt; they stay as they are"
                );
                *w = RepairWait::default();
            } else {
                w.failed = true;
                w.not_before = Some(now() + REPAIR_PAUSE);
                self.repair.store(true, SeqCst);
            }
            return;
        };
        let due = self.repair.clone();
        let wait = self.repair_wait.clone();
        self.change(move |i| {
            // another index replaced that one ([`Shared::set`]): nothing to repair in it
            if i.epoch != epoch {
                return;
            }
            let mut w = wait.lock().unwrap_or_else(|e| e.into_inner());
            if i.generation != generation {
                w.lost = (w.lost + 1).min(5);
                w.not_before = Some(now() + REPAIR_PAUSE * (1 << (w.lost - 1)));
                due.store(true, SeqCst);
                return;
            }
            *w = RepairWait::default();
            i.by_name = n.by_name;
            i.subtypes = n.subtypes;
            i.shared = n.shared;
            i.stray.clear();
            i.generation += 1;
            i.floor = i.generation;
            i.changes.clear();
        });
    }
    /// Replaces the index. Generations keep counting up from the old one's, so a result cached
    /// against the old index is never taken for one of the new. Files the old one waits to read
    /// again are not read into it.
    pub fn set(&self, mut index: Index) {
        self.rescan
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        // its name maps are built from its files: nothing to rebuild
        self.repair.store(false, std::sync::atomic::Ordering::SeqCst);
        *self.repair_wait.lock().unwrap_or_else(|e| e.into_inner()) = RepairWait::default();
        self.change(move |i| {
            index.generation += i.generation + 1;
            index.floor = index.generation;
            index.epoch = i.epoch + 1;
            index.changes.clear();
            *i = index;
        });
    }
    /// Applies a change of `p` that dies halfway (tests).
    #[cfg(test)]
    pub fn fail_change_of(&self, p: &Path) {
        let reading = self.read();
        let q = p.to_path_buf();
        self.queue(
            Of::File(q.clone()),
            Box::new(move |i: &mut Index| {
                i.by_name
                    .entry("B".into())
                    .or_default()
                    .push((Arc::from(q.as_path()), 0));
                panic!("cut short");
            }),
        );
        drop(reading);
        self.settle();
    }
    /// Waits until the queued changes are in (the worker never holds the lock long).
    #[cfg(test)]
    pub fn settle(&self) {
        while !self.flush() {
            std::thread::yield_now();
        }
    }
}

/// Runs the thread at the editor's priority while it lives: a thread below it (the worker)
/// that holds the index's write lock would make the editor wait behind lower work. `None` where
/// that cannot be done (Linux: an unprivileged thread cannot lower its nice value again); the
/// editor's next frame applies the changes then ([`Shared::on_wake`]).
struct Boost {
    #[cfg(target_os = "macos")]
    was: Option<(libc::qos_class_t, i32)>,
}

impl Boost {
    fn start() -> Option<Boost> {
        #[cfg(test)]
        if test_hooks::boost_refused() {
            return None;
        }
        #[cfg(target_os = "macos")]
        {
            use libc::qos_class_t::*;
            let mut class = QOS_CLASS_UNSPECIFIED;
            let mut rel = 0;
            unsafe {
                libc::pthread_get_qos_class_np(libc::pthread_self(), &mut class, &mut rel);
            }
            let low = matches!(class, QOS_CLASS_UTILITY | QOS_CLASS_BACKGROUND);
            if low {
                unsafe {
                    libc::pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
                }
            }
            Some(Boost {
                was: low.then_some((class, rel)),
            })
        }
        #[cfg(target_os = "linux")]
        {
            // below the editor: niced past the process's first thread (the editor's); a whole
            // process started with `nice` is not
            let (me, editor) = unsafe {
                (
                    libc::getpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t),
                    libc::getpriority(libc::PRIO_PROCESS, libc::getpid() as libc::id_t),
                )
            };
            (!below_the_editor(me, editor)).then_some(Boost {})
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        Some(Boost {})
    }
}

/// Whether a thread at nice value `me` runs below the editor's thread at `editor`.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn below_the_editor(me: i32, editor: i32) -> bool {
    me > editor
}

/// Ways for tests to make this thread's next index steps fail or wait.
#[cfg(test)]
pub(crate) mod test_hooks {
    use std::cell::{Cell, RefCell};
    use std::sync::mpsc::{Receiver, Sender};

    thread_local! {
        /// [`super::Boost::start`] refuses on this thread (Linux below the editor).
        pub static NO_BOOST: Cell<bool> = const { Cell::new(false) };
        /// [`super::Index::insert_scanned`] panics on this thread.
        pub static PANIC_ON_INSERT: Cell<bool> = const { Cell::new(false) };
        /// [`super::Boost::start`] says it started on the first and waits for the second.
        pub static BOOST_GATE: RefCell<Option<(Sender<()>, Receiver<()>)>> =
            const { RefCell::new(None) };
        /// Runs in [`super::Shared::rescan`] after the files were read, before they are put in.
        pub static WHILE_READING_AGAIN: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
        /// Runs in [`super::Shared::repair`] after the files were read, before the rebuild.
        pub static WHILE_REBUILDING: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
        /// The time [`super::now`] gives on this thread (the repair pause never runs out by
        /// itself while a test runs slowly).
        pub static CLOCK: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
    }

    pub(super) fn boost_refused() -> bool {
        BOOST_GATE.with_borrow(|g| {
            if let Some((entered, go)) = g {
                let _ = entered.send(());
                let _ = go.recv_timeout(std::time::Duration::from_secs(30));
            }
        });
        NO_BOOST.get()
    }
}

impl Drop for Boost {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some((class, rel)) = self.was {
            unsafe {
                libc::pthread_set_qos_class_self_np(class, rel);
            }
        }
    }
}

/// One search hit.
#[derive(Clone, Debug)]
pub struct Hit {
    pub name: String,
    pub detail: String,
    pub path: PathBuf,
    pub offset: usize,
    pub score: u32,
}

impl Index {
    /// Scans all code files on all cores.
    pub fn build(paths: &[PathBuf]) -> Index {
        let code: Vec<&PathBuf> = paths.iter().filter(|p| is_code(p)).collect();
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        let chunk = code.len().div_ceil(threads).max(1);
        let scanned: Vec<(PathBuf, FileSyms)> = std::thread::scope(|s| {
            let jobs: Vec<_> = code
                .chunks(chunk)
                .map(|c| {
                    s.spawn(move || {
                        let mut seen = HashSet::new();
                        c.iter()
                            .filter_map(|p| {
                                let mut f = scan_file(p, &std::fs::read_to_string(p).ok()?);
                                share(&mut f, &mut seen);
                                Some(((*p).clone(), f))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            jobs.into_iter()
                .flat_map(|j| j.join().unwrap_or_default())
                .collect()
        });
        let mut index = Index::default();
        for (p, f) in scanned {
            index.insert_scanned(p, f);
        }
        index
    }

    /// Adds a file whose symbols were already scanned (e.g. on a worker thread).
    pub fn insert_scanned(&mut self, path: PathBuf, syms: impl Into<Arc<FileSyms>>) {
        #[cfg(test)]
        assert!(!test_hooks::PANIC_ON_INSERT.get(), "a bug while inserting");
        let syms = syms.into();
        self.remove(&path);
        // entries a failed change of it left under its names: each name has it once
        if self.stray.remove(&path) {
            for k in names_of(&syms) {
                if let Some(v) = self.by_name.get_mut(&k) {
                    v.retain(|(p, _)| **p != *path);
                }
            }
            for k in supers_of(&syms) {
                if let Some(v) = self.subtypes.get_mut(&k) {
                    v.retain(|p| **p != *path);
                }
            }
        }
        let shared: Arc<Path> = Arc::from(path.as_path());
        for (i, d) in syms.decls.iter().enumerate() {
            let at = (shared.clone(), i as u32);
            self.by_name.entry(d.name.clone()).or_default().push(at);
        }
        for k in supers_of(&syms) {
            self.subtypes.entry(k).or_default().push(shared.clone());
        }
        self.shared.insert(path.clone(), shared.clone());
        self.files.insert(path, syms);
        self.generation += 1;
        self.log_change(shared);
    }

    fn log_change(&mut self, p: Arc<Path>) {
        if self.changes.len() == CHANGES_KEPT {
            self.changes.pop_front();
        }
        self.changes.push_back((self.generation, p));
    }

    /// Files changed after generation `since`, or `None` when that is older than the log.
    pub fn changed_since(&self, since: u64) -> Option<Vec<Arc<Path>>> {
        if since < self.floor {
            return None;
        }
        let oldest = self.changes.front().map_or(self.generation, |(g, _)| *g);
        if since + 1 < oldest && self.changes.len() == CHANGES_KEPT {
            return None;
        }
        Some(
            self.changes
                .iter()
                .filter(|(g, _)| *g > since)
                .map(|(_, p)| p.clone())
                .collect(),
        )
    }

    pub fn update(&mut self, path: &Path, src: &str) {
        if is_code(path) {
            self.insert_scanned(path.to_path_buf(), scan_file(path, src));
        }
    }

    pub fn remove(&mut self, path: &Path) {
        let Some(old) = self.files.remove(path) else {
            return;
        };
        if let Some(p) = self.shared.remove(path) {
            self.generation += 1;
            self.log_change(p);
        }
        for k in names_of(&old) {
            if let Some(v) = self.by_name.get_mut(&k) {
                v.retain(|(p, _)| **p != *path);
                if v.is_empty() {
                    self.by_name.remove(&k);
                }
            }
        }
        for k in supers_of(&old) {
            if let Some(v) = self.subtypes.get_mut(&k) {
                v.retain(|p| **p != *path);
                if v.is_empty() {
                    self.subtypes.remove(&k);
                }
            }
        }
        self.generation += 1;
    }

    /// Takes `path` out of the files after a change of it failed halfway, with the names and
    /// supertypes of its symbols, as [`Index::remove`] does: no scan of every name (this may
    /// run on the editor's thread). Entries the failed change put in stay until the file goes
    /// back in ([`Index::insert_scanned`] drops them under its names) or the worker rebuilds
    /// the name maps; lookups skip them meanwhile ([`Index::named`]).
    fn take_out(&mut self, path: &Path) {
        self.remove(path);
        self.shared.remove(path);
        self.stray.insert(path.to_path_buf());
        self.generation += 1;
        self.log_change(Arc::from(path));
    }

    /// Drops every file under `dir` (a deleted folder): one range of the sorted paths, not a scan
    /// of every file.
    pub fn remove_under(&mut self, dir: &Path) {
        for p in self.files_under(dir) {
            self.remove(&p);
        }
    }

    /// The files under `dir`, sorted.
    pub fn files_under(&self, dir: &Path) -> Vec<PathBuf> {
        self.shared
            .range::<Path, _>((std::ops::Bound::Included(dir), std::ops::Bound::Unbounded))
            .map(|(p, _)| p)
            .take_while(|p| p.starts_with(dir))
            .cloned()
            .collect()
    }

    /// Declarations named exactly `name`, without scanning the whole project.
    pub fn named<'a>(
        &'a self,
        name: &str,
    ) -> impl Iterator<Item = (&'a PathBuf, &'a FileSyms, &'a Decl)> + 'a {
        self.by_name
            .get_key_value(name)
            .into_iter()
            .flat_map(|(name, v)| v.iter().map(move |at| (name, at)))
            .filter_map(move |(name, (p, i))| {
                let (p, f) = self.files.get_key_value(&**p)?;
                // a name a failed change left behind may point at another declaration now
                let d = f.decls.get(*i as usize).filter(|d| d.name == *name)?;
                Some((p, &**f, d))
            })
    }

    /// Declarations whose container is `name` (members of a class).
    pub fn members<'a>(&'a self, container: &str) -> impl Iterator<Item = &'a Decl> + 'a {
        let key = self
            .by_name
            .get_key_value(container)
            .map(|(k, _)| k.as_str());
        self.named(container).flat_map(move |(_, f, _)| {
            f.decls
                .iter()
                .filter(move |d| d.container.as_deref().is_some_and(|c| Some(c) == key))
        })
    }

    pub fn symbol_count(&self) -> usize {
        self.files.values().map(|f| f.decls.len()).sum()
    }

    /// Fuzzy "Go to class" (types only) or "Go to symbol" (everything).
    pub fn search(&self, query: &str, types_only: bool, limit: usize) -> Vec<Hit> {
        self.find(query, types_only, limit, false, &|_| Near::default())
    }

    /// [`Index::search`] where items of one name go as Android Studio's [`same_name_order`],
    /// nearer by `near` first. `qualified`: a qualifier (`ui.Main`) also matches the package and
    /// container (Go to Class and Symbol; Search Everywhere keeps the name search, so its files
    /// keep their place).
    pub fn find(
        &self,
        query: &str,
        types_only: bool,
        limit: usize,
        qualified: bool,
        near: &dyn Fn(&Path) -> Near,
    ) -> Vec<Hit> {
        // the map's own order changes with each start: equal hits go by [`same_name_order`], then
        // by path (an empty query takes the first files by path, with no order of its own;
        // walking them all that way for each key typed is slower)
        // (only stars and spaces: every name, as an empty query)
        let all = query.bytes().all(|b| b == b'*' || b == b' ');
        let items = || {
            let files: Box<dyn Iterator<Item = (&PathBuf, &Arc<FileSyms>)>> = if all {
                let paths = self.shared.keys();
                Box::new(paths.filter_map(|p| self.files.get_key_value(p)))
            } else {
                Box::new(self.files.iter())
            };
            files
                .flat_map(|(p, f)| f.decls.iter().map(move |d| (p, &**f, d)))
                .filter(move |(_, _, d)| !types_only || d.kind.is_type())
        };
        type Item<'x> = (&'x PathBuf, &'x FileSyms, &'x Decl);
        fn parts<'x>(x: &Item<'x>) -> Qualified<'x> {
            [x.1.package.as_str(), x.2.outer.as_deref().unwrap_or(""), x.2.name.as_str()]
        }
        let by_path = |a: &Item, b: &Item| {
            let at = || ((near(a.0), parts(a)), (near(b.0), parts(b)));
            same_name_order(&a.2.name, &b.2.name, at).then(a.0.cmp(b.0))
        };
        let named = items().map(|x| (&*x.1.package, x.2.container.as_deref(), &*x.2.name, x));
        qualified
            .then(|| rank_qualified(query, named, limit, by_path))
            .flatten()
            .unwrap_or_else(|| {
                rank(query, CaseMatching::Ignore, items(), |x| &x.2.name, limit, by_path)
            })
            .into_iter()
            .map(|(score, (p, f, d))| Hit {
                name: d.name.clone(),
                detail: describe(f, d),
                path: p.clone(),
                offset: d.offset,
                score,
            })
            .collect()
    }

    /// Where `name` is declared. Prefers the current file, then imported and same-package declarations.
    pub fn definitions(&self, name: &str, from: &Path) -> Vec<Hit> {
        let here = self.files.get(from);
        let mut hits: Vec<Hit> = self
            .named(name)
            .map(|(p, f, d)| {
                let fq = qualified(f, d);
                let score = if p == from {
                    3
                } else if here.is_some_and(|h| {
                    h.imports.iter().any(|i| {
                        **i == *fq || i.ends_with(".*") && fq.starts_with(i.trim_end_matches('*'))
                    })
                }) {
                    2
                } else if here.is_some_and(|h| h.package == f.package) {
                    1
                } else {
                    0
                };
                Hit {
                    name: d.name.clone(),
                    detail: describe(f, d),
                    path: p.clone(),
                    offset: d.offset,
                    score,
                }
            })
            .collect();
        hits.sort_by(|a, b| b.score.cmp(&a.score).then(a.path.cmp(&b.path)));
        hits
    }

    /// Completion candidates for an identifier prefix: one per name, exact-case prefix first.
    pub fn complete(&self, prefix: &str, limit: usize) -> Vec<Hit> {
        let names = self.by_name.keys().map(String::as_str);
        let mut top = rank_names(prefix, names, limit * 4);
        top.sort_by_key(|(score, n)| (!n.starts_with(prefix), std::cmp::Reverse(*score)));
        top.into_iter()
            .take(limit)
            .filter_map(|(score, n)| {
                let (p, f, d) = self.named(n).next()?;
                Some(Hit {
                    name: d.name.clone(),
                    detail: describe(f, d),
                    path: p.clone(),
                    offset: d.offset,
                    score,
                })
            })
            .collect()
    }

    /// Fully qualified name of a type or top-level declaration, for adding an import.
    pub fn import_for(&self, name: &str) -> Option<String> {
        self.named(name)
            .find(|(_, _, d)| d.kind.is_type() || d.container.is_none())
            .map(|(_, f, d)| qualified(f, d))
    }

    /// Classes that extend or implement `name`, directly or through other classes (breadth first).
    pub fn implementations(&self, name: &str) -> Vec<Hit> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut queue = std::collections::VecDeque::from([name.to_string()]);
        let fun_interface = self
            .named(name)
            .any(|(_, _, d)| d.kind == Kind::Interface && d.has_modifier("fun"));
        while let Some(n) = queue.pop_front() {
            for p in self.subtypes.get(&n).into_iter().flatten() {
                let Some((p, f)) = self.files.get_key_value(&**p) else {
                    continue;
                };
                if fun_interface && n == name {
                    for &(_, at) in f.sams.iter().filter(|(s, _)| **s == *n) {
                        if seen.insert((p.clone(), at)) {
                            out.push(sam_hit(p, f, &n, at));
                        }
                    }
                }
                for d in f
                    .decls
                    .iter()
                    .filter(|d| d.kind.is_type() && d.supers.contains(&n))
                {
                    if seen.insert((p.clone(), d.offset)) && out.len() < 500 {
                        out.push(hit(p, f, d));
                        queue.push_back(d.name.clone());
                    }
                }
            }
        }
        out
    }

    /// Members named `member` inside the type `container`, with their files.
    fn members_named<'a>(
        &'a self,
        container: &str,
        member: &'a str,
    ) -> impl Iterator<Item = (&'a PathBuf, &'a FileSyms, &'a Decl)> + 'a {
        let key = self
            .by_name
            .get_key_value(container)
            .map(|(k, _)| k.as_str());
        self.named(container).flat_map(move |(p, f, _)| {
            f.decls
                .iter()
                .filter(move |d| {
                    d.name == member && d.container.as_deref().is_some_and(|c| Some(c) == key)
                })
                .map(move |d| (p, f, d))
        })
    }

    /// Kotlin Multiplatform: the `actual`s of an `expect` declaration, or the `expect` of an
    /// `actual` one. They share the name, the package and the enclosing class, in other files;
    /// each hit's detail starts with its source set (`androidMain · …`).
    pub fn counterparts(&self, path: &Path, f: &FileSyms, d: &Decl) -> Vec<Hit> {
        match kmp_role(f, d) {
            Some(role) => self.counterparts_as(path, f, d, role),
            None => Vec::new(),
        }
    }

    /// [`Index::counterparts`] of a declaration whose role (`expect` or `actual`) is known.
    pub fn counterparts_as(&self, path: &Path, f: &FileSyms, d: &Decl, role: &str) -> Vec<Hit> {
        let want = if role == "expect" { "actual" } else { "expect" };
        let mut hits: Vec<Hit> = self
            .named(&d.name)
            .filter(|(p, g, x)| {
                p.as_path() != path
                    && g.package == f.package
                    && x.container == d.container
                    && x.kind == d.kind
                    && kmp_role(g, x) == Some(want)
            })
            .map(|(p, g, x)| {
                let mut h = hit(p, g, x);
                h.detail = format!("{} · {}", source_set(p), h.detail);
                h
            })
            .collect();
        hits.sort_by(|a, b| a.detail.cmp(&b.detail));
        hits
    }

    /// The declaration an `override` member overrides: the nearest supertype of `container`
    /// that declares `member`.
    pub fn overridden(&self, container: &str, member: &str) -> Option<Hit> {
        let mut seen = std::collections::HashSet::new();
        let mut queue: std::collections::VecDeque<String> = self
            .named(container)
            .filter(|(_, _, d)| d.kind.is_type())
            .flat_map(|(_, _, d)| d.supers.clone())
            .collect();
        while let Some(s) = queue.pop_front() {
            if !seen.insert(s.clone()) {
                continue;
            }
            if let Some((p, f, d)) = self.members_named(&s, member).next() {
                return Some(hit(p, f, d));
            }
            queue.extend(
                self.named(&s)
                    .filter(|(_, _, d)| d.kind.is_type())
                    .flat_map(|(_, _, d)| d.supers.clone()),
            );
        }
        None
    }

    /// Each member of the type `container` (each file once), with its file.
    fn members_in<'a>(
        &'a self,
        container: &'a str,
    ) -> impl Iterator<Item = (&'a PathBuf, &'a FileSyms, &'a Decl)> + 'a {
        let mut files: Vec<(&PathBuf, &FileSyms)> =
            self.named(container).map(|(p, f, _)| (p, f)).collect();
        files.dedup_by(|a, b| a.0 == b.0);
        files.into_iter().flat_map(move |(p, f)| {
            f.decls
                .iter()
                .filter(move |d| d.container.as_deref() == Some(container))
                .map(move |d| (p, f, d))
        })
    }

    /// [`Index::overridden`] for every member name of `container` at once, by one walk up its
    /// supertypes (lenses of a class with thousands of members).
    pub fn overridden_in(&self, container: &str) -> HashMap<String, Hit> {
        let supers = |n: &str| -> Vec<String> {
            self.named(n)
                .filter(|(_, _, d)| d.kind.is_type())
                .flat_map(|(_, _, d)| d.supers.clone())
                .collect()
        };
        let (mut out, mut seen) = (HashMap::new(), HashSet::new());
        let mut queue = std::collections::VecDeque::from(supers(container));
        while let Some(s) = queue.pop_front() {
            if !seen.insert(s.clone()) {
                continue;
            }
            // the nearest supertype that declares a name wins, like `overridden`
            for (p, f, d) in self.members_in(&s) {
                out.entry(d.name.clone()).or_insert_with(|| hit(p, f, d));
            }
            queue.extend(supers(&s));
        }
        out
    }

    /// [`Index::member_implementations`] for every member name of `container` at once.
    pub fn member_implementations_in(&self, container: &str) -> HashMap<String, Vec<Hit>> {
        let mut out: HashMap<String, Vec<Hit>> = HashMap::new();
        for c in self.implementations(container) {
            let class = c.name.rsplit('.').next().unwrap_or(&c.name);
            for (p, f, d) in self.members_in(class) {
                if d.has_modifier("override") {
                    out.entry(d.name.clone()).or_default().push(hit(p, f, d));
                }
            }
        }
        out
    }

    /// `override` members named `member` in the classes that implement `container`.
    pub fn member_implementations(&self, container: &str, member: &str) -> Vec<Hit> {
        self.implementations(container)
            .iter()
            .flat_map(|c| {
                let class = c.name.rsplit('.').next().unwrap_or(&c.name).to_string();
                self.members_named(&class, member)
                    .filter(|(_, _, d)| d.has_modifier("override"))
                    .map(|(p, f, d)| hit(p, f, d))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    pub fn find_decl(&self, name: &str, kind: Kind) -> Option<&Decl> {
        self.named(name).map(|(_, _, d)| d).find(|d| d.kind == kind)
    }

    pub fn find_type(&self, name: &str) -> Option<&Decl> {
        self.named(name)
            .map(|(_, _, d)| d)
            .find(|d| d.kind.is_type())
    }
}

/// Points repeated strings (imports, annotations, modifiers, container names) at one copy per
/// worker: on a 12k-file project most imports repeat in hundreds of files.
fn share(f: &mut FileSyms, seen: &mut HashSet<Atom>) {
    let mut one = |a: &mut Atom| match seen.get(a) {
        Some(x) => *a = x.clone(),
        None => {
            seen.insert(a.clone());
        }
    };
    f.imports.iter_mut().for_each(&mut one);
    for d in &mut f.decls {
        d.annotations.iter_mut().for_each(&mut one);
        d.modifiers.iter_mut().for_each(&mut one);
        if let Some(c) = &mut d.container {
            one(c);
        }
    }
}

/// `expect` or `actual`: the declaration's own modifier, or for a member, its class's `expect`
/// (members of an `expect class` carry no modifier of their own).
/// The simple name of a type: `List<Api>?` → `List`, `com.x.Api` → `Api`.
pub fn type_name(ty: &str) -> String {
    let t = ty.trim().trim_end_matches('?');
    let t = t.split('<').next().unwrap_or(t);
    t.rsplit('.').next().unwrap_or(t).trim().to_string()
}

pub fn kmp_role(f: &FileSyms, d: &Decl) -> Option<&'static str> {
    kmp_role_in(d, &expect_types(f))
}

/// The names of a file's `expect` types, for [`kmp_role_in`].
pub fn expect_types(f: &FileSyms) -> HashSet<&str> {
    f.decls
        .iter()
        .filter(|x| x.kind.is_type() && x.has_modifier("expect"))
        .map(|x| x.name.as_str())
        .collect()
}

/// [`kmp_role`] with the file's `expect` types found once (lenses ask for every declaration).
pub fn kmp_role_in(d: &Decl, expect_types: &HashSet<&str>) -> Option<&'static str> {
    if d.has_modifier("expect") {
        return Some("expect");
    }
    if d.has_modifier("actual") {
        return Some("actual");
    }
    expect_types
        .contains(d.container.as_deref()?)
        .then_some("expect")
}

/// The source set of a file: the folder after `src/` (`commonMain`, `androidMain`, `test`).
pub fn source_set(p: &Path) -> String {
    let mut it = p.components().map(|c| c.as_os_str().to_string_lossy());
    it.by_ref().find(|c| c == "src");
    it.next().map(|c| c.into_owned()).unwrap_or_default()
}

fn names_of(f: &FileSyms) -> Vec<String> {
    let mut v: Vec<String> = f.decls.iter().map(|d| d.name.clone()).collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn supers_of(f: &FileSyms) -> Vec<String> {
    let mut v: Vec<String> = f
        .decls
        .iter()
        .flat_map(|d| d.supers.iter().cloned())
        .chain(f.sams.iter().map(|(n, _)| n.to_string()))
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// A `Name { … }` lambda, named after the declaration it is in.
fn sam_hit(p: &Path, f: &FileSyms, name: &str, at: usize) -> Hit {
    let inside = f.decls.iter().rfind(|d| d.offset < at);
    Hit {
        name: match inside {
            Some(d) => format!("{name} {{ }} in {}", d.name),
            None => format!("{name} {{ }}"),
        },
        detail: inside.map_or(String::new(), |d| describe(f, d)),
        path: p.to_path_buf(),
        offset: at,
        score: 0,
    }
}

fn hit(p: &Path, f: &FileSyms, d: &Decl) -> Hit {
    Hit {
        name: match &d.container {
            Some(c) => format!("{c}.{}", d.name),
            None => d.name.clone(),
        },
        detail: describe(f, d),
        path: p.to_path_buf(),
        offset: d.offset,
        score: 0,
    }
}

pub fn qualified(f: &FileSyms, d: &Decl) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if !f.package.is_empty() {
        parts.push(&f.package);
    }
    if let Some(c) = &d.container {
        parts.push(c);
    }
    parts.push(&d.name);
    parts.join(".")
}

/// Short signature shown next to a symbol: `fun UserCard(user: User, …)  com.example.ui`.
pub fn describe(f: &FileSyms, d: &Decl) -> String {
    let mut s = String::new();
    if d.is_composable() {
        s.push_str("@Composable ");
    }
    s.push_str(if d.kind == Kind::Property && d.mutable {
        "var"
    } else {
        d.kind.label()
    });
    if d.kind == Kind::Fun {
        let ps: Vec<String> = d
            .params
            .iter()
            .map(|p| format!("{}: {}", p.name, p.ty))
            .collect();
        s.push_str(&format!("({})", ps.join(", ")));
    }
    if !d.ty.is_empty() {
        s.push_str(&format!(": {}", d.ty));
    }
    let place = match &d.container {
        Some(c) if f.package.is_empty() => c.to_string(),
        Some(c) => format!("{}.{}", f.package, c),
        None => f.package.clone(),
    };
    if !place.is_empty() {
        s.push_str(&format!("  {place}"));
    }
    s
}

/// Splits a line and column off the end of a Go to query, as Android Studio's
/// `(.+?)(?::|@|,| |#|#L|\?l=| on line | at line |:line |:?\(|:?\[)(\d+)?(?:\W(\d+)?)?[)\]]?`:
/// `Main.kt:12`, `Main:12:5`, `Main(12)`, `Main#L12`. Gives the name and the two numbers (None
/// when absent or over `i32`), or None when the whole query does not have that shape.
fn line_split(q: &str) -> Option<(&str, Option<i32>, Option<i32>)> {
    const SEPS: [&str; 14] = [
        ":", "@", ",", " ", "#", "#L", "?l=", " on line ", " at line ", ":line ", ":(", "(", ":[",
        "[",
    ];
    let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let end = |s: &str| matches!(s, "" | ")" | "]");
    for (i, ch) in q.char_indices() {
        // the shortest name first, each separator in the pattern's order
        for sep in SEPS.iter().filter(|_| i > 0) {
            let Some(t) = q[i..].strip_prefix(sep) else {
                continue;
            };
            let (line, t) = t.split_at(digits(t));
            if end(t) {
                return Some((&q[..i], line.parse().ok(), None));
            }
            // Java's `\W` is any character but an ASCII letter, digit or `_`
            let Some(c) = t.chars().next().filter(|c| !c.is_ascii_alphanumeric() && *c != '_') else {
                continue;
            };
            let (col, t) = t[c.len_utf8()..].split_at(digits(&t[c.len_utf8()..]));
            if end(t) {
                return Some((&q[..i], line.parse().ok(), col.parse().ok()));
            }
        }
        // Java's `.` stops at a line break, so the name never holds one
        if matches!(ch, '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            return None;
        }
    }
    None
}

/// The name Go to searches for, as Android Studio's `ChooseByNamePopup.getTransformedPattern`:
/// the query without a line and column at its end, with its trailing space kept. `class` is
/// Some(true) for classes, Some(false) for symbols and None for files; a class or symbol query
/// with `#` or `$` keeps its text (Android Studio reads those as a member or an inner class).
pub fn goto_name(q: &str, class: Option<bool>) -> String {
    match line_split(q) {
        Some((name, ..)) if class.is_none() || !q.contains(['#', '$']) => {
            name.to_string() + if q.ends_with(' ') { " " } else { "" }
        }
        _ => q.to_string(),
    }
}

/// The 1-based line and column the picked Go to hit opens at, from the same query, as Android
/// Studio's `SearchEverywhereNavigationHandler`: a column alone opens line 1, a line alone column
/// 1, and a 0 is no number. None when the query names neither.
pub fn goto_line(q: &str) -> Option<(usize, usize)> {
    let (_, line, col) = line_split(q)?;
    let [line, col] = [line, col].map(|n| n.filter(|&n| n > 0).map(|n| n as usize));
    line.or(col)?;
    Some((line.unwrap_or(1), col.unwrap_or(1)))
}

/// Fuzzy-ranks `items` by `key` and keeps the best `limit`, without allocating per item, in any
/// letter case (as Android Studio's Go to dialogs: `mAct` finds `MainActivity`). An exact match,
/// then a prefix, scores higher, the one written as the query is first; shorter names win ties,
/// then the input order. An empty query keeps the input order.
pub fn rank_by<T>(
    query: &str,
    items: impl Iterator<Item = T>,
    key: impl Fn(&T) -> &str,
    limit: usize,
) -> Vec<(u32, T)> {
    rank(query, CaseMatching::Ignore, items, key, limit, |_, _| std::cmp::Ordering::Equal)
}

/// [`rank_by`] of names that come in no fixed order (the keys of a hash map): equal ones by name.
/// For completion: a capital letter in the prefix must match a capital.
pub fn rank_names<'a>(
    query: &str,
    names: impl Iterator<Item = &'a str>,
    limit: usize,
) -> Vec<(u32, &'a str)> {
    rank(query, CaseMatching::Smart, names, |n| n, limit, |a, b| a.cmp(b))
}

/// The score added to an exact qualified match (`foo.Bar` for foo.Bar).
const EXACT: u32 = 1_000_000;

/// `letters` then `sep` found in order in `hay`, in any case: how much of `hay` follows them.
fn letters_gap(letters: &[char], sep: char, hay: &str) -> Option<usize> {
    let hay = hay.to_lowercase();
    let (mut rest, mut end) = (hay.char_indices(), 0);
    for &q in letters.iter().chain(&[sep]) {
        let (i, c) = rest.find(|&(_, c)| c == q)?;
        end = i + c.len_utf8();
    }
    Some(hay.len() - end)
}

/// Go to Class and Symbol with a qualifier (`ui.Main`, `Outer.Inner`), as IntelliJ's
/// `DefaultChooseByNameItemProvider`: the part after the last `.` ranks the name; the part before
/// it must match the package and container in any case, as its `*qual*.*` full matcher (the
/// letters in order, as its getMandatorySubsequence). Of equal names an exact qualified end comes
/// first (`isExactQualifiedMatch`), then the nearer qualifier. Items: package, container, name,
/// item. `None` for a query without `.`, a name outside ASCII, or with nucleo's own syntax: those
/// keep the name search.
pub fn rank_qualified<'a, T>(
    query: &str,
    items: impl Iterator<Item = (&'a str, Option<&'a str>, &'a str, T)>,
    limit: usize,
    tie: impl Fn(&T, &T) -> std::cmp::Ordering,
) -> Option<Vec<(u32, T)>> {
    if query.contains(['!', '^', '\'', '$', '\\']) {
        return None;
    }
    // as IntelliJ: an `@` before an annotation goes; `#` names a member as `.` does
    // (`pkg.Cls#method` from Copy Reference)
    let raw = query;
    let query = query.strip_prefix('@').unwrap_or(query).replace('#', ".");
    let (qual, name) = query.rsplit_once('.')?;
    if name.is_empty() || !name.is_ascii() {
        return None;
    }
    let items: Vec<_> = items.collect();
    // `name` ranked among the items whose package and container match `qual`
    let mut hits: Vec<(u32, usize)> = {
        let letters: Vec<char> =
            qual.to_lowercase().chars().filter(|&c| c != '*' && c != ' ').collect();
        let exact = format!(".{qual}.");
        let typed = name.trim_end();
        // each package and container once: (gap, length, the typed qualifier ends it)
        let mut fit = HashMap::new();
        let kept = items.iter().enumerate().filter_map(|(i, &(package, container, n, _))| {
            let (gap, len, end) = fit.entry((package, container)).or_insert_with(|| {
                let mut hay = String::new();
                for s in [package, container.unwrap_or("")].into_iter().filter(|s| !s.is_empty()) {
                    hay = hay + s + ".";
                }
                let end = format!(".{hay}").ends_with(&exact);
                let gap = letters_gap(&letters, '.', &hay);
                (gap, hay.len(), end)
            });
            Some((!(*end && n == typed), (*gap)?, *len, n, i))
        });
        type Q<'b> = (bool, usize, usize, &'b str, usize);
        let order = |a: &Q, b: &Q| {
            (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)).then_with(|| tie(&items[a.4].3, &items[b.4].3))
        };
        let ranked = rank(name, CaseMatching::Ignore, kept, |x| x.3, limit, order);
        // as IntelliJ's EXACT_MATCH_BONUS: an exact one stays in a list that joins other lists
        ranked.into_iter().map(|(s, x)| (if x.0 { s } else { s + EXACT }, x.4)).collect()
    };
    // as IntelliJ: the part after a `*` in the name is a name too, among the items whose whole
    // name has the letters of the whole query in order (`foo.Goo*method`, `foo.goo get*name`).
    // The part after the last `*` is in each longer one, so it alone finds all they find
    // (a star with text after it only: `foo.Goo* *` lists all that fit, `ui.*` does not)
    // a part of only stars after a star (`bar*Goo* *`) takes any name: all that fit
    let only_stars = |(i, _): (usize, &str)| {
        let s = name[i + 1..].trim_end();
        !s.is_empty() && s.trim_start_matches(['*', ' ']).is_empty()
    };
    let last = name.trim_end_matches(['*', ' ']).rsplit_once('*').map_or("", |x| x.1);
    let after = if name.match_indices('*').any(only_stars) { "" } else { last };
    if name.trim_end().find('*').is_some_and(|i| i + 1 < name.trim_end().len()) {
        let whole = query.replace('*', "");
        let full = |i: &usize| {
            let (p, c, n, _) = &items[*i];
            let parts = [*p, c.unwrap_or(""), *n].into_iter().filter(|s| !s.is_empty());
            parts.collect::<Vec<_>>().join(".")
        };
        let fit = (0..items.len()).filter(|i| in_order(&whole, &full(i))).map(|i| (i, items[i].2));
        let by = |a: &(usize, &str), b: &(usize, &str)| tie(&items[a.0].3, &items[b.0].3);
        let more = rank(after, CaseMatching::Ignore, fit, |x| x.1, limit, by);
        let seen: HashSet<usize> = hits.iter().map(|x| x.1).collect();
        hits.extend(more.into_iter().map(|(s, x)| (s, x.0)).filter(|x| !seen.contains(&x.1)));
        hits.sort_by_key(|x| std::cmp::Reverse(x.0));
        hits.truncate(limit);
    }
    // a `#` may be part of a name in backticks (`issue#123`): master's own hits for it, as they
    // were, first
    if raw.contains('#') {
        let by = |a: &(usize, &str), b: &(usize, &str)| tie(&items[a.0].3, &items[b.0].3);
        let all = items.iter().enumerate().map(|(i, x)| (i, x.2));
        let named = rank(raw, CaseMatching::Ignore, all, |x| x.1, limit, by);
        let seen: HashSet<usize> = named.iter().map(|x| x.1 .0).collect();
        let rest = hits.into_iter().filter(|x| !seen.contains(&x.1));
        let named = named.into_iter().map(|(s, x)| (s + 2 * EXACT, x.0));
        hits = named.chain(rest).take(limit).collect();
    }
    let mut items: Vec<Option<T>> = items.into_iter().map(|x| Some(x.3)).collect();
    Some(hits.into_iter().filter_map(|(s, i)| Some((s, items[i].take()?))).collect())
}

/// Go to File with a folder in the query (`foo/index`), as IntelliJ's `GotoFileItemProvider`: the
/// part after the last `/` ranks the file name; the part before it must match the folder path from
/// the project root as `*foo*/*`, in any case (`getQualifiedNameMatcher`). Of equal names the one
/// whose matched folder is nearer the file comes first (its gap penalty). Items: the path from the
/// project root with `/`, from the root folder's name (IntelliJ reads a pasted path both ways),
/// and the item. `None` for a query without `/`, or with nucleo's own syntax
/// (`! ^ ' $` or a backslash): those keep the file name search.
pub fn rank_paths<'a, T>(
    query: &str,
    items: impl Iterator<Item = (&'a str, T)>,
    limit: usize,
) -> Option<Vec<(u32, T)>> {
    if query.contains(['!', '^', '\'', '$', '\\']) {
        return None;
    }
    let (folders, name) = query.rsplit_once('/')?;
    // nucleo ranks the name: outside ASCII it keeps the earlier search (docs item 2, a fold assert)
    if !name.is_ascii() {
        return None;
    }
    // as IntelliJ: a path ending in `/` names a folder, no file
    if name.is_empty() {
        return Some(Vec::new());
    }
    // `.` and empty folder parts go, `..` takes the part before it (`./a`, `a/./b`, `a/../b`,
    // `a//b`); a last `.` is the name (`foo/.`: foo's files with a dot)
    let mut parts = Vec::new();
    for s in folders.split('/') {
        match s {
            "" | "." => {}
            ".." => _ = parts.pop(),
            s => parts.push(s),
        }
    }
    parts.push(name);
    let q = parts.join("/");
    let q = q.as_str();
    let name_of = |p: &'a str| p.rsplit('/').next().unwrap_or(p);
    let Some((dir, name)) = q.rsplit_once('/') else {
        return Some(rank_by(q, items.map(|(p, t)| (name_of(p), t)), |x| x.0, limit)
            .into_iter()
            .map(|(s, (_, t))| (s, t))
            .collect());
    };
    // IntelliJ's `*dir*/*` in any case, as its getMandatorySubsequence: the folder letters in
    // order, over the slashes. The gap: what follows the last one (a nearer folder first).
    let dir: Vec<char> = dir.to_lowercase().chars().filter(|&c| c != '*' && c != ' ').collect();
    let gap = |p: &str| letters_gap(&dir, '/', p);
    // each folder once
    let mut fit = HashMap::new();
    let kept = items.filter_map(|(p, t)| {
        let (parent, name) = match p.rsplit_once('/') {
            Some((d, n)) => (&p[..=d.len()], n),
            None => ("/", p),
        };
        let g = (*fit.entry(parent).or_insert_with(|| gap(parent)))?;
        Some((g, parent.len(), name, t))
    });
    let tie = |a: &(usize, usize, &str, T), b: &(usize, usize, &str, T)| {
        (a.0, a.1).cmp(&(b.0, b.1))
    };
    let ranked = rank(name, CaseMatching::Ignore, kept, |x| x.2, limit, tie);
    Some(ranked.into_iter().map(|(s, x)| (s, x.3)).collect())
}

/// A star query as `rank` matches it. As IntelliJ: one `* ` at the end goes (`foo * ` is `foo `,
/// the name ends there), then stars at the end take the rest of the name with the spaces before
/// them (`foo *`); a star inside is a space.
fn star_query(query: &str) -> String {
    let q = query.trim_start_matches('*');
    let q = q.strip_suffix("* ").unwrap_or(q);
    let q = if q.ends_with('*') { q.trim_end_matches(['*', ' ']) } else { q };
    q.replace('*', " ")
}

/// The case term of a Go to list (`qualified`: ranked by [`rank_qualified`], which ranks the part
/// after the last `.` or `#`): `name` is not written as the query is.
pub fn other_case(query: &str, qualified: bool, name: &str) -> bool {
    let dotted = query.strip_prefix('@').unwrap_or(query).replace('#', ".");
    let query = match dotted.rsplit_once('.') {
        Some((_, n)) if qualified && !n.is_empty() && n.is_ascii()
            && !query.contains(['!', '^', '\'', '$', '\\']) => n,
        _ => query,
    };
    let query = query.char_indices().nth(1000).map_or(query, |(i, _)| &query[..i]);
    let star = query.contains('*') && !query.contains(['!', '^', '\'', '$', '\\']);
    let query = if star { star_query(query) } else { query.to_string() };
    let ascii = query.is_ascii() && name.is_ascii();
    !name.starts_with(if ascii { query.trim() } else { &query })
}

fn rank<T>(
    query: &str,
    case: CaseMatching,
    items: impl Iterator<Item = T>,
    key: impl Fn(&T) -> &str,
    limit: usize,
    tie: impl Fn(&T, &T) -> std::cmp::Ordering,
) -> Vec<(u32, T)> {
    // no typed query is that long; it keeps nucleo's u16 score of a word from overflowing
    let query = query.char_indices().nth(1000).map_or(query, |(i, _)| &query[..i]);
    // Go to dialogs only: completion keeps its own rule
    let goto = matches!(case, CaseMatching::Ignore);
    // IntelliJ's wildcard `*`: any text. One at the start is the `*` Go to puts there itself, one
    // at the end (also before end spaces) asks for nothing more, one inside splits the query as a
    // space does (`Collec*Util`; IntelliJ `isWildcard` is `*` or a space). With nucleo's own
    // syntax in it (`user$*holder`, `!test*`) a star query keeps its earlier meaning.
    // IntelliJ's length limits count the stars (`short` below).
    let typed = query.len();
    let star = goto && query.contains('*') && !query.contains(['!', '^', '\'', '$', '\\']);
    let starred;
    let query = if star {
        starred = star_query(query);
        starred.as_str()
    } else {
        query
    };
    if query.is_empty() {
        return items.take(limit).map(|t| (0, t)).collect();
    }
    // the earlier search: for a name outside ASCII (Kotlin and Java names are ASCII), and the case
    // rule of any query the piece rule does not check
    let old = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    let mut matcher = Matcher::new(Config::DEFAULT);
    let mut buf = Vec::new();
    // a capital asks for that capital (a word start): only a lowercase query gets the bonus of a
    // name in another case (`SA`: `ServiceAccessor` before `sache`)
    let lower = !query.chars().any(char::is_uppercase);
    // the query without the spaces around it (`grdebT `, ` Boo`)
    let core = query.trim();
    // nucleo's own syntax (`^a`, `a$`, `!a`, `'a`, `a\ b`) keeps nucleo's meaning: no space rule
    // (an operator starts or ends a word; `User$ViewHolder` is a name)
    let syntax = query.contains('\\')
        || query.split(' ').any(|w| w.starts_with(['!', '^', '\'']) || w.ends_with('$'));
    // one word with a capital (IntelliJ's separators `_ . -` in it): pieces and humps (`PS.kt`)
    // IntelliJ: no camel humps or end space rule past 100 letters
    // (`MAX_CAMEL_HUMP_MATCHING_LENGTH`; its pattern has Go to's `*` and the spaces)
    let short = typed < 100;
    let plain = goto
        && !lower
        && short
        && core.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    // any case only where the piece rule decides (one word, no space around it): another query
    // with a capital (`Main Activity`, `File `, `User$VH`, past 100 letters) keeps the case rule
    // of the earlier search, so it finds no name that search did not (a lowercase query: any case)
    let pattern = match plain && core.len() == query.len() {
        true => Pattern::parse(query, case, Normalization::Smart),
        false => old.clone(),
    };
    // IntelliJ: a space at the end asks the match to end the name, unless a capital or a digit
    // comes before it (`Collections `: not `CollectionSplitter`).
    // shortcut: only the last letter is checked, and any space in the name lets it through
    let end = core
        .chars()
        .next_back()
        .filter(|c| {
            let digit = c.is_ascii_digit();
            goto && !syntax && short && query.ends_with(' ') && !c.is_uppercase() && !digit
        });
    // as IntelliJ: a capital only at the start does not make a query mixed (`Of`: `Open file`)
    // IntelliJ keeps the query's letters in order across spaces (`Main Activity`: not
    // `activity_main`, `nameContainsAllMeaningfulCharsInOrder`)
    let ordered = goto && !syntax && short && query.contains(' ');
    let mixed =
        core.chars().any(char::is_lowercase) && core.chars().skip(1).any(char::is_uppercase);
    let (mut ends, mut next) = (Vec::new(), Vec::new());
    let mut scored: Vec<(u32, bool, usize, T)> = items
        .enumerate()
        .filter_map(|(i, t)| {
            let k = key(&t);
            if goto && !(query.is_ascii() && k.is_ascii()) {
                // (a star still asks for the query's letters in order)
                if star && !in_order(query, k) {
                    return None;
                }
                // as before this change, unchanged (a known limit: no Go to rule outside ASCII)
                let s = old.score(Utf32Str::new(k, &mut buf), &mut matcher)?;
                let prefix = k.get(..query.len()).is_some_and(|p| p.eq_ignore_ascii_case(query));
                let bonus = match (prefix, k.len() == query.len()) {
                    (true, true) => 10_000,
                    (true, false) => 1_000,
                    _ => 0,
                };
                let score = (s + bonus).saturating_sub(k.len() as u32);
                return Some((score, !k.starts_with(query), i, t));
            }
            if plain && !pieces(core.as_bytes(), k, mixed, &mut ends, &mut next) {
                return None;
            }
            if let Some(l) = end
                && !k.contains(' ')
                && !k.chars().next_back().is_some_and(|c| c.to_lowercase().eq(l.to_lowercase()))
            {
                return None;
            }
            if ordered && !in_order(query, k) {
                return None;
            }
            let s = pattern.score(Utf32Str::new(k, &mut buf), &mut matcher)?;
            let prefix = k.get(..core.len()).is_some_and(|p| p.eq_ignore_ascii_case(core));
            let exact = k.len() == core.len();
            // written as the query is first, even before a full name in another case
            // (`xfile`: `xfile_baton` before `XFile`)
            // (completion: a prefix in any case, as before)
            let bonus = match (goto && k.starts_with(core), prefix && (lower || !goto), exact) {
                (true, _, true) => 40_000,
                (true, _, false) => 20_000,
                (_, true, true) => 10_000,
                (_, true, false) => 1_000,
                _ => 0,
            };
            let hump = if plain { humps(core, k) } else { 0 };
            let score = (s + bonus + hump).saturating_sub(k.len() as u32);
            let other_case = !k.starts_with(core);
            Some((score, other_case, i, t))
        })
        .collect();
    // a full order, so the same query always gives the same list; of equal scores first the names
    // written as the query is (`move` before `Move`), then as the caller gives them
    let order = |a: &(u32, bool, usize, T), b: &(u32, bool, usize, T)| {
        (b.0.cmp(&a.0))
            .then(a.1.cmp(&b.1))
            .then_with(|| tie(&a.3, &b.3))
            .then(a.2.cmp(&b.2))
    };
    if scored.len() > limit {
        scored.select_nth_unstable_by(limit, order);
        scored.truncate(limit);
    }
    scored.sort_unstable_by(order);
    scored.into_iter().map(|(s, _, _, t)| (s, t)).collect()
}

/// Android Studio's proximity of an item to the file open in the editor (`PathProximityComparator`
/// with its weighers in their registered order), more is nearer: opened in a tab, in the same
/// folder, the same source root, the module (2 the same, 1 another of the project, 0 a library),
/// main 3 / test 2 / resources 1, the SDK (always 0: no SDK class is listed), and last a class
/// with its source (`isCompiledWithoutSource`).
/// Not ported: last use (G8) and the module's resolve scope (docs/known-search-issues.md).
pub type Near = [u8; 7];

/// [`Near`] of `p` with `here` the file in the editor (`open`: in a tab; `module`: the module's
/// folder, none for a library). No file: as Android Studio with no context, every item in the same
/// folder and an item of no module in the same module (`null == null`). Library hits use it too
/// (a library path is no module's), in their own order and where they join the project's.
pub fn near<'a>(
    p: &Path,
    here: Option<&Path>,
    open: impl Fn(&Path) -> bool,
    module: impl Fn(&Path) -> Option<&'a Path>,
    known: impl Fn(&Path, &str) -> bool,
) -> Near {
    let m = module(p);
    let same = here.map(&module).unwrap_or(None) == m;
    let mut n = [0, 1, 0, if same { 2 } else { m.is_some() as u8 }, 0, 0, 1];
    // a source root is one of a module's (a `src` above the module's folder is none)
    let root_of = |p: &Path| {
        let m = module(p)?;
        let (r, k) = source_root(p.strip_prefix(m).ok()?)?;
        let set = r.iter().nth(1)?.to_str()?;
        known(m, set).then(|| (m.join(r), k))
    };
    if let Some(h) = here {
        let root = root_of(p);
        n[0] = open(p) as u8;
        n[1] = (p.parent() == h.parent()) as u8;
        n[2] = (root.is_some() && root == root_of(h)) as u8;
        n[4] = root.map_or(0, |r| r.1);
    }
    n
}

/// A file's source root (`src/<set>/<java|kotlin|resources>`, `p` from its module's folder) and
/// its kind as Android Studio's `DirectoryTypeWeigher`: sources 3, test sources 2, resources 1.
fn source_root(p: &Path) -> Option<(PathBuf, u8)> {
    let c: Vec<_> = p.iter().collect();
    let root = |k: &std::ffi::OsStr| ["java", "kotlin", "resources"].iter().any(|r| k == *r);
    // Gradle's source roots: `src` right in the module's folder (its set: [`known_set`])
    if c.len() < 4 || c[0] != "src" || !root(c[2]) {
        return None;
    }
    let set = c[1].to_string_lossy();
    let test = set.starts_with("test") || set.starts_with("androidTest") || set.ends_with("Test");
    let kind = if c[2] == "resources" { 1 } else if test { 2 } else { 3 };
    Some((p.iter().take(3).collect(), kind))
}

/// `s` in lower case, with the final `ς` as `σ` (the same in a word, alone and at its end).
pub fn lower(s: &str) -> String {
    s.to_lowercase().replace('ς', "σ")
}

/// Whether a source set is one Gradle registers (docs/known-search-issues.md section 13): a
/// default one (`main`, `debug`, `release`, `test`, `androidTest`, `testFixtures`, and those three
/// tests for `debug` or `release`), or one whose whole name is in `build`, the module's build file
/// text in [`lower`] case (a flavor `free`; `freeDebug` only when the build file names it).
pub fn known_set(set: &str, build: &str) -> bool {
    let types = ["", "Debug", "Release"];
    let test = |t: &&str| set.strip_prefix(*t).is_some_and(|r| types.contains(&r));
    ["main", "debug", "release"].contains(&set)
        || ["test", "androidTest", "testFixtures"].iter().any(test)
        || build.contains(&lower(set))
}

/// An item's qualified name as its parts: package, container, name.
pub type Qualified<'a> = [&'a str; 3];

/// The chars of `package.container.name` without the empty parts (no String for each compare),
/// each `.` as `\0` as in Android Studio (`UNIVERSAL_SEPARATOR_CHAR`: `p.A` before `p.A-B`), and
/// without the backticks of an escaped Kotlin name (`` `Z` `` is `Z`).
fn qualified_chars(q: Qualified<'_>) -> impl Iterator<Item = char> + '_ {
    let parts = q.into_iter().filter(|s| !s.is_empty()).enumerate();
    fn chars(s: &str) -> impl Iterator<Item = char> + '_ {
        s.chars().filter(|&c| c != '`').map(|c| if c == '.' { '\0' } else { c })
    }
    parts.flat_map(|(i, s)| (i > 0).then_some('\0').into_iter().chain(chars(s)))
}

/// Android Studio's order of items with an equal score: by name without case (the names list's
/// `compareToIgnoreCase`), then the name; in one name (`processByNames`) the nearer first, then
/// the qualified name without case (`MatchResult.compareTo`). `of`: each item's [`Near`] and
/// qualified name, asked only for one name.
/// Not ported: the match degree of the query on the qualified name, which comes before that name
/// in `MatchResult.compareTo` (docs/known-search-issues.md).
pub fn same_name_order<'q>(
    a: &str,
    b: &str,
    of: impl FnOnce() -> ((Near, Qualified<'q>), (Near, Qualified<'q>)),
) -> std::cmp::Ordering {
    // an escaped Kotlin name without its backticks, as Android Studio's name
    let (a, b) = (a.trim_matches('`'), b.trim_matches('`'));
    ignore_case(a, b).then(a.cmp(b)).then_with(|| {
        let ((na, fa), (nb, fb)) = of();
        nb.cmp(&na).then_with(|| fold_cmp(qualified_chars(fa), qualified_chars(fb)))
    })
}

/// The bytes of `s` in ASCII lower case.
pub fn ascii_lower(s: &str) -> impl Iterator<Item = u8> + '_ {
    s.bytes().map(|c| c.to_ascii_lowercase())
}

/// Java's `String.compareToIgnoreCase`: char by char, upper case then lower case of each (one
/// char each, as `Character.toUpperCase`: `ı` is `I`, `ß` stays), then the length.
pub fn ignore_case(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        return ascii_lower(a).cmp(ascii_lower(b));
    }
    fold_cmp(a.chars(), b.chars())
}

/// [`ignore_case`] of two char sequences.
fn fold_cmp(a: impl Iterator<Item = char>, b: impl Iterator<Item = char>) -> std::cmp::Ordering {
    fn one(mut m: impl Iterator<Item = char>, c: char) -> char {
        match (m.next(), m.next()) {
            (Some(x), None) => x,
            _ => c,
        }
    }
    // Java's simple lower case of `İ` is `i`, the first char of the full one
    let fold = |c: char| {
        if c.is_ascii() {
            return c.to_ascii_lowercase();
        }
        let u = one(c.to_uppercase(), c);
        u.to_lowercase().next().unwrap_or(u)
    };
    a.map(fold).cmp(b.map(fold))
}

/// [`rank_by`] with an order for equal scores.
pub fn rank_by_tie<T>(
    query: &str,
    items: impl Iterator<Item = T>,
    key: impl Fn(&T) -> &str,
    limit: usize,
    tie: impl Fn(&T, &T) -> std::cmp::Ordering,
) -> Vec<(u32, T)> {
    rank(query, CaseMatching::Ignore, items, key, limit, tie)
}

/// As IntelliJ's `isWordStart`: a digit, a capital after a non-capital, a capital after a capital
/// when a lowercase letter follows (`SDKAdapter`: `A`), or a letter after no letter or digit.
fn word_start(name: &str, i: usize) -> bool {
    let n = name.as_bytes();
    // ASCII around `i` (most names): the same rule on bytes, no decoding (search speed)
    if let Some(&c) = n.get(i)
        && c.is_ascii()
        && (i == 0 || n[i - 1].is_ascii())
        && n.get(i + 1).is_none_or(u8::is_ascii)
    {
        let prev = i.checked_sub(1).map(|j| n[j]);
        return if c.is_ascii_uppercase() {
            !prev.is_some_and(|p| p.is_ascii_uppercase())
                || n.get(i + 1).is_some_and(u8::is_ascii_lowercase)
        } else {
            let after_letter = prev.is_some_and(|p| p.is_ascii_alphanumeric());
            c.is_ascii_digit() || (c.is_ascii_alphabetic() && !after_letter)
        };
    }
    if !name.is_char_boundary(i) {
        return false;
    }
    let mut next = name[i..].chars();
    let (Some(c), prev) = (next.next(), name[..i].chars().next_back()) else {
        return false;
    };
    if c.is_uppercase() {
        let lower_next = next.next().is_some_and(char::is_lowercase);
        return !prev.is_some_and(char::is_uppercase) || lower_next;
    }
    c.is_ascii_digit() || (c.is_alphabetic() && !prev.is_some_and(letter))
}

/// IntelliJ's `isLetterOrDigit`. shortcut: digits outside ASCII count as no letter.
fn letter(c: char) -> bool {
    c.is_alphabetic() || c.is_ascii_digit()
}

/// Android Studio's piece rule (IntelliJ `MinusculeMatcherImpl`): the query is cut into pieces,
/// each written together in the name. The first piece starts at a word start, or inside a word
/// with 3 letters (or the whole query); a later one at a word start or with a separator, and in a
/// query with both cases (a capital after the first letter) a lowercase letter starts one only
/// after a separator in the query. Inside a piece any case fits; in such a query a capital starts
/// one inside a word only on a capital. After two query digits a piece does not jump over another
/// digit (`V12`: not `v102`). `ends` and `next` are buffers.
fn pieces(
    query: &[u8],
    name: &str,
    mixed: bool,
    ends: &mut Vec<bool>,
    next: &mut Vec<bool>,
) -> bool {
    // most names lack a letter: out before any table (memchr: this runs on every name)
    let (n, mut at) = (name.as_bytes(), 0);
    for q in query {
        match memchr::memchr2(q.to_ascii_lowercase(), q.to_ascii_uppercase(), &n[at..]) {
            Some(i) => at += i + 1,
            None => return false,
        }
    }
    table(query, name, mixed, ends, next)
}

/// `pieces` on a table.
fn table(
    query: &[u8],
    name: &str,
    mixed: bool,
    ends: &mut Vec<bool>,
    next: &mut Vec<bool>,
) -> bool {
    let n = name.as_bytes();
    if n.len() < query.len() {
        return false;
    }
    let fits = |k: usize, i: usize| n[i].eq_ignore_ascii_case(&query[k]);
    let m = query.len().min(3);
    // a first piece inside a word: its first `m` letters together from byte `s`
    let mid = |s: usize| {
        (0..m).all(|j| fits(j, s + j))
            && !(mixed && query[0].is_ascii_uppercase() && !n[s].is_ascii_uppercase())
            && !word_start(name, s)
    };
    // ends[j]: the query so far can end just before byte j
    ends.clear();
    ends.resize(n.len() + 1, false);
    for (k, &q) in query.iter().enumerate() {
        next.clear();
        next.resize(n.len() + 1, false);
        let may_start = !(mixed && q.is_ascii_lowercase())
            || (k > 0 && !query[k - 1].is_ascii_alphanumeric());
        let digits = k > 0 && q.is_ascii_digit() && query[k - 1].is_ascii_digit();
        let mut before = false;
        for i in 0..n.len() {
            // shortcut: IntelliJ drops the whole piece start here, this drops only this path
            before |= ends[i] && !(digits && n[i].is_ascii_digit() && n[i] != q);
            if !fits(k, i) {
                continue;
            }
            let start = word_start(name, i) || !q.is_ascii_alphanumeric();
            next[i + 1] = if k == 0 { start } else { ends[i] || (before && start && may_start) };
        }
        if k + 1 == m {
            for s in (0..=n.len() - m).filter(|&s| mid(s)) {
                next[s + m] = true;
            }
        }
        std::mem::swap(ends, next);
        // before the first `m` letters a piece inside a word may still come
        if !ends.contains(&true) && (k + 1 >= m || !(0..=n.len() - m).any(mid)) {
            return false;
        }
    }
    true
}

/// The letters of `query` (not its spaces) in `name` in the same order, in any case.
fn in_order(query: &str, name: &str) -> bool {
    let mut rest = name.chars().flat_map(char::to_lowercase);
    query.chars().filter(|&c| c != ' ').flat_map(char::to_lowercase).all(|q| rest.any(|c| c == q))
}

/// Android Studio's camel humps: each capital of the query on the same capital at a word start,
/// taken from left to right on a walk that takes the whole query, counts for the name (`SA`:
/// `ServiceAccessor` before `sache`, `mAct`: `MainActivity` before `Mact`). A word start the walk
/// jumps over after its first letter counts against it (IntelliJ's `skippedHumps`).
fn humps(query: &str, name: &str) -> u32 {
    let n = name.as_bytes();
    let start = |i: usize| word_start(name, i);
    let (mut from, mut sum, mut skipped, mut lowered) = (0, 0u32, 0, 0);
    for q in query.bytes() {
        let same = |i: &usize| n[*i].eq_ignore_ascii_case(&q);
        let hump = match q.is_ascii_uppercase() {
            // the query's own capital only (IntelliJ: a capital on a lowercase hump is -1)
            true => (from..n.len()).find(|&i| n[i] == q && start(i)),
            false => None,
        };
        // a hump counts only on a walk that takes every letter of the query
        let Some(i) = hump.or_else(|| (from..n.len()).find(same)) else {
            return 0;
        };
        // each own capital counts, on a hump or not (IntelliJ `evaluateCaseMatching`: `XML`)
        if n[i] == q && q.is_ascii_uppercase() {
            sum += 300;
        }
        // a lowercase query letter on a capital counts against (`ProVi`: `ProjectView` first)
        lowered += u32::from(q.is_ascii_lowercase() && n[i].is_ascii_uppercase());
        if from > 0 {
            // a separator is a hump of its own (IntelliJ `nextWord`)
            let sep = |j: usize| {
                name.is_char_boundary(j) && name[j..].chars().next().is_some_and(|c| !letter(c))
            };
            skipped += (from..i).filter(|&j| start(j) || sep(j)).count() as u32;
        }
        from = i + 1;
    }
    sum.saturating_sub(skipped * 100 + lowered * 50)
}

#[cfg(test)]
#[path = "index_intellij_cases.rs"]
mod intellij_cases;

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn go_to_reads_a_line_after_the_name_as_android_studio() {
        // each row: the query, then Android Studio's name, line and column (from its pattern run
        // by Python's `re` in ASCII mode, as Java runs it)
        type Split<'a> = Option<(&'a str, Option<i32>, Option<i32>)>;
        let rows: &[(&str, Split)] = &[
            ("Main:12", Some(("Main", Some(12), None))),
            ("Main:12:5", Some(("Main", Some(12), Some(5)))),
            ("Main:", Some(("Main", None, None))),
            ("Main:0", Some(("Main", Some(0), None))),
            ("Main::5", Some(("Main", None, Some(5)))),
            ("Main:0:5", Some(("Main", Some(0), Some(5)))),
            (":12", None),
            ("Main:12a", None),
            ("a:1:2:3", Some(("a:1", Some(2), Some(3)))),
            ("Main.kt:3", Some(("Main.kt", Some(3), None))),
            ("ui/Main.kt:3", Some(("ui/Main.kt", Some(3), None))),
            ("foo.Bar:7", Some(("foo.Bar", Some(7), None))),
            ("Main 12", Some(("Main", Some(12), None))),
            ("Main,12", Some(("Main", Some(12), None))),
            ("Main@12", Some(("Main", Some(12), None))),
            ("Main#12", Some(("Main", Some(12), None))),
            ("Main#L12", Some(("Main", Some(12), None))),
            ("Main?l=12", Some(("Main", Some(12), None))),
            ("Main on line 12", Some(("Main", Some(12), None))),
            ("Main at line 12", Some(("Main", Some(12), None))),
            ("Main:line 12", Some(("Main", Some(12), None))),
            ("Main(12)", Some(("Main", Some(12), None))),
            ("Main:(12)", Some(("Main", None, Some(12)))),
            ("Main[12]", Some(("Main", Some(12), None))),
            ("Main:[12:4]", Some(("Main", Some(12), Some(4)))),
            ("Main(12", Some(("Main", Some(12), None))),
            ("run(", Some(("run", None, None))),
            ("run()", Some(("run", None, None))),
            ("foo bar", None),
            ("foo bar 12", Some(("foo bar", Some(12), None))),
            ("Main ", Some(("Main", None, None))),
            ("Main:12 ", Some(("Main", Some(12), None))),
            ("Main:99999999999", Some(("Main", None, None))),
            ("Main:99999999999:5", Some(("Main", None, Some(5)))),
            ("Main:2147483647", Some(("Main", Some(2147483647), None))),
            ("Main:2147483648", Some(("Main", None, None))),
            ("Maîn:3", Some(("Maîn", Some(3), None))),
            ("Main:é", Some(("Main", None, None))),
            ("Main:3é4", Some(("Main", Some(3), Some(4)))),
            ("Main:3:4)", Some(("Main", Some(3), Some(4)))),
            ("Main:3))", Some(("Main", Some(3), None))),
            ("Main:3)]", Some(("Main", Some(3), None))),
            ("Main:12\n", Some(("Main", Some(12), None))),
            ("a\nb:3", None),
            ("Goo*zzz:4", Some(("Goo*zzz", Some(4), None))),
            ("^Main:3", Some(("^Main", Some(3), None))),
            ("Main$:3", Some(("Main$", Some(3), None))),
            ("issue#123", Some(("issue", Some(123), None))),
            ("Foo#bar", None),
            ("Foo#bar:3", Some(("Foo#bar", Some(3), None))),
            ("Main_:12", Some(("Main_", Some(12), None))),
            ("Main:_12", None),
            ("Main:12_", None),
            ("x:1", Some(("x", Some(1), None))),
        ];
        for (q, want) in rows {
            assert_eq!(line_split(q), *want, "{q:?}");
        }
        // a long query: no slow scan, the same answer
        let long = "Ab".repeat(1500) + ":12:5";
        assert_eq!(line_split(&long), Some((&long[..3000], Some(12), Some(5))));
        let colons = ":".repeat(3000);
        assert_eq!(line_split(&colons), Some((&colons[..2998], None, None)));
        let spaced = "x ".repeat(1500);
        assert_eq!(line_split(&spaced), Some((&spaced[..2999], None, None)));

        // the name searched for keeps a trailing space; a class or symbol with `#` or `$` keeps
        // its text, a file does not
        for (q, class, want) in [
            ("Main:12", None, "Main"),
            ("Main:12", Some(true), "Main"),
            ("Main:12:5", Some(false), "Main"),
            ("Main:12 ", None, "Main "),
            ("Main ", Some(true), "Main "),
            ("foo bar", None, "foo bar"),
            ("foo bar 12", Some(false), "foo bar"),
            ("run(", Some(false), "run"),
            ("ui/Main.kt:3", None, "ui/Main.kt"),
            ("foo.Bar:7", Some(true), "foo.Bar"),
            ("issue#123", Some(false), "issue#123"),
            ("issue#123", Some(true), "issue#123"),
            ("issue#123", None, "issue"),
            ("Foo$1:3", Some(true), "Foo$1:3"),
            ("Foo$1:3", None, "Foo$1"),
            ("Main:12a", None, "Main:12a"),
            ("", None, ""),
            // a space, `,` or a symbol after the name fits the pattern too, as in Android Studio
            ("Api 26", Some(false), "Api"),
            ("Main,12", Some(true), "Main"),
            ("foo !", None, "foo"),
            ("foo.Goo* *", Some(true), "foo.Goo*"),
            ("foo.Goo*  ", Some(true), "foo.Goo* "),
            ("!foo:3", None, "!foo"),
            ("'foo:3", Some(true), "'foo"),
            ("foo 'bar", None, "foo 'bar"),
            ("foo !bar", Some(false), "foo !bar"),
            ("foo\\:3", None, "foo\\"),
            ("foo \\x", None, "foo \\x"),
            ("ab$ 3", None, "ab$"),
            ("ab$ 3", Some(true), "ab$ 3"),
            ("^ab$", Some(false), "^ab$"),
        ] {
            assert_eq!(goto_name(q, class), want, "{q:?} {class:?}");
        }

        // the 1-based line and column the hit opens at: a 0 or a number over `i32` is none
        for (q, want) in [
            ("Main:12", Some((12, 1))),
            ("Main:12:5", Some((12, 5))),
            ("Main::5", Some((1, 5))),
            ("Main:0:5", Some((1, 5))),
            ("Main:12:0", Some((12, 1))),
            ("Main:0", None),
            ("Main:", None),
            ("Main", None),
            ("foo bar", None),
            ("Main:99999999999", None),
            ("Main:99999999999:5", Some((1, 5))),
            ("issue#123", Some((123, 1))),
            ("Main(12)", Some((12, 1))),
        ] {
            assert_eq!(goto_line(q), want, "{q:?}");
        }
    }

    #[test]
    fn a_word_start_next_to_a_letter_outside_ascii_follows_the_same_rule() {
        // a capital in a run of capitals, a digit after a letter, a capital before a lowercase
        assert!(!word_start("ÉAB", 2));
        assert!(word_start("é1", 2));
        assert!(word_start("ÉAé", 2));
        assert!(!word_start("éa", 2));
    }

    #[test]
    fn a_search_gives_the_same_list_each_time() {
        // two indexes: each has its own hash order, as two starts of the app
        let lists = [(); 2].map(|_| {
            let mut i = Index::default();
            for n in 0..40 {
                let file = format!("package p{n}\nclass Same\nfun same{:02}() {{}}\n", n % 20);
                i.update(Path::new(&format!("/p/F{n:02}.kt")), &file);
            }
            let hits = |q| -> Vec<_> {
                let found = i.search(q, false, 15);
                found.into_iter().map(|h| (h.name, h.path)).collect()
            };
            let names = i.complete("same", 5).into_iter().map(|h| h.name);
            let names: Vec<_> = names.collect();
            (hits("same"), hits("Same"), names, hits(""))
        });
        assert_eq!(lists[0], lists[1]);
        assert_eq!(lists[0].1[0].1, Path::new("/p/F00.kt"), "equal names in path order");
        assert_eq!(lists[0].3[0].1, Path::new("/p/F00.kt"), "an empty query too");
    }

    #[test]
    fn of_equal_hits_the_one_written_as_the_query_comes_first() {
        let names = ["MOVE", "Move", "move", "moves", "Moves"];
        for limit in [1, names.len()] {
            for (query, first) in [("move", "move"), ("mov", "move"), ("Move", "Move")] {
                let found = rank_by(query, names.iter(), |n| n, limit);
                assert_eq!(*found[0].1, first, "{query}, {limit} at most");
            }
        }
    }

    #[test]
    fn go_to_class_with_a_qualifier_matches_the_package_as_android_studio() {
        type D = (&'static str, Option<&'static str>, &'static str);
        let ask = |q: &str, ds: &[D], limit| {
            let items = ds.iter().map(|&(p, c, n)| (p, c, n, (p, c, n)));
            rank_qualified(q, items, limit, |_, _| std::cmp::Ordering::Equal)
        };
        let names = |q: &str, ds: &[D]| -> Vec<String> {
            let v = ask(q, ds, 60).expect("a qualified query");
            let full = |(p, c, n): D| [p, c.unwrap_or(""), n].into_iter().filter(|s| !s.is_empty());
            v.into_iter().map(|x| full(x.1).collect::<Vec<_>>().join(".")).collect()
        };
        // IntelliJ ChooseByNameTest: test_qualified_name_matching
        let bars = [("foo.bar", None, "Bar"), ("goo.baz", None, "Bar")];
        assert_eq!(names("foo.Bar", &bars), ["foo.bar.Bar"]);
        assert_eq!(names("foo.bar.Bar", &bars), ["foo.bar.Bar"]);
        assert_eq!(names("goo.Bar", &bars), ["goo.baz.Bar"]);
        assert_eq!(names("goo.baz.Bar", &bars), ["goo.baz.Bar"]);
        // test_find_method_by_qualified_name: the class counts, parts may be left out, `#` too
        let goo = [("foo.bar", Some("Goo"), "zzzZzz")];
        let qs = ["goo.zzzZzz", "foo.bar.goo.zzzZzz", "foo.zzzZzz", "bar.goo.zzzZzz", "Goo#zzzZzz"];
        // test_allow_name_separators_inside_wildcard: a `*` may take the dots
        assert_eq!(names("foo.Goo*zzz", &goo), ["foo.bar.Goo.zzzZzz"]);
        let get = [("foo", Some("Goo"), "getName")];
        assert_eq!(names("foo.Goo*get*Name", &get), ["foo.Goo.getName"]);
        assert_eq!(names("foo.bar*Goo", &[("foo.bar", None, "Goo")]), ["foo.bar.Goo"]);
        assert!(ask("foo.Goo*zzz", &[("foo", Some("Goo"), "zzz")], 60).unwrap()[0].0 < EXACT);
        assert!(names("foo.Goo*zzz", &[("bar", None, "zzz")]).is_empty());
        assert_eq!(names("foo.goo get*name", &get), ["foo.Goo.getName"]);
        // a name in backticks with a `#` is found as before, also past many exact ones
        assert_eq!(names("issue#123", &[("demo", None, "issue#123")]), ["demo.issue#123"]);
        let in_goo = |i| (&*format!("p{i}").leak(), Some("Goo"), "run");
        let mut runs: Vec<D> = (0..60).map(in_goo).collect();
        runs.push(("demo", None, "Goo#run"));
        assert!(names("Goo#run", &runs).contains(&"demo.Goo#run".to_string()));
        // its score keeps it first when the lists join
        assert!(ask("Goo#run", &runs, 60).unwrap()[0].0 >= 2 * EXACT);
        let long = format!("ui.{}MAIN", "*".repeat(97));
        assert_eq!(names(&long, &[("ui", None, "Main")]).len(), 1);
        assert_eq!(names("foo.Goo*zzz* ", &[("foo", Some("Goo"), "zzz")]).len(), 1);
        assert_eq!(names("foo.Goo* *", &[("foo", Some("Goo"), "zzz")]).len(), 1);
        assert_eq!(names("foo.bar*Goo* *", &[("foo.bar", Some("Goo"), "zzz")]).len(), 1);
        // the last part still picks: `foo.Gooz.zz` has the letters, not `zzz` in its name
        let near = [("foo", Some("Gooz"), "zz")];
        assert!(names("foo.Goo*zzz", &near).is_empty());
        assert!(names("foo.Goo*zzz*", &near).is_empty());
        assert!(names("foo..*Bar", &[("foo", None, "Bar")]).is_empty());
        let issue = |i| (&*format!("p{i}").leak(), None, "issue#123");
        let mut issues: Vec<D> = vec![("a.very.long.package", None, "issue#123")];
        issues.extend((0..60).map(issue));
        assert_eq!(names("issue#123", &issues)[0], "a.very.long.package.issue#123");
        // every star is tried
        let deep = [("com.app.data.user.profile.image.cache.disk.entry.store", None, "Main")];
        let q = "com.app*data*user*profile*image*cache*disk*entry*store*Main";
        assert_eq!(names(q, &deep).len(), 1);
        for q in qs {
            assert_eq!(names(q, &goo), ["foo.bar.Goo.zzzZzz"], "{q}");
        }
        // the name keeps the Go to rules; of equal names the exact qualified end first
        let ui = [("com.app.ui", None, "MainActivity"), ("com.other", None, "Main")];
        assert_eq!(names("ui.mainact", &ui), ["com.app.ui.MainActivity"]);
        let two = [("x.ab", None, "Main"), ("x", Some("Ab"), "Main"), ("x.cab", None, "Main")];
        assert_eq!(names("x.Ab.Main", &two)[0], "x.Ab.Main");
        assert_eq!(names("Ab.Main", &two).len(), 3);
        // a leading dot asks for some qualifier; a star, a space, two dots in the qualifier
        assert_eq!(names(".Main", &[("", None, "Main"), ("a", None, "Main")]), ["a.Main"]);
        assert_eq!(names("c*ui.Main", &ui), ["com.app.ui.MainActivity"]);
        assert_eq!(names("app ui.Main", &ui), ["com.app.ui.MainActivity"]);
        assert_eq!(names("app..Main", &ui), ["com.app.ui.MainActivity"]);
        // a file name finds no class; a long query: no fault
        assert!(names("Main.kt", &ui).is_empty() && names("build.gradle.kts", &ui).is_empty());
        names(&format!("{}.Main", "a".repeat(2100)), &ui);
        // no dot, a dot at the end, nucleo's own syntax, a name outside ASCII: the name search
        let qs = ["Main", "ui.", "!ui.Main", "^ui.Main", "'ui.Main", "ui.Main$", "ui\\.Main"];
        for q in qs.into_iter().chain(["ui.Mé"]) {
            assert!(ask(q, &ui, 60).is_none(), "{q}");
        }
        // an exact qualified end gets IntelliJ's bonus, also with a space at the end; `@` goes
        let bars = [("foo.p", None, "Bar"), ("foo", None, "Bar")];
        let v = ask("foo.Bar ", &bars, 60).unwrap();
        assert!(v[0].1 .0 == "foo" && v[0].0 >= EXACT && v[1].0 < EXACT);
        assert_eq!(names("@foo.Bar", &bars).len(), 2);
        // a project search: Go to Class and Symbol take the qualifier, Everywhere keeps the names
        let i = index();
        let user = |h: Vec<Hit>| h.into_iter().map(|h| h.detail).collect::<Vec<_>>();
        assert_eq!(user(i.find("data.User", true, 10, true, &|_| Near::default())).len(), 2);
        assert!(i.search("data.User", true, 10).is_empty());
        // the qualifier is matched before the limit
        let mut all: Vec<D> = (0..100).map(|i| (&*format!("p{i}").leak(), None, "Main")).collect();
        all.push(("want", None, "Main"));
        assert_eq!(ask("want.Main", &all, 5).unwrap().len(), 1);
    }

    #[test]
    fn go_to_file_with_a_folder_matches_the_path_as_android_studio() {
        let paths = |q: &str, ps: &[&'static str]| -> Vec<&'static str> {
            let v = rank_paths(q, ps.iter().map(|p| (*p, *p)), 60).expect("a folder query");
            v.into_iter().map(|x| x.1).collect()
        };
        // IntelliJ ChooseByNameTest: the nearer folder first, then the shorter folder path
        let idx = ["foo/bar/index.html", "bar/foo/index.html", "foo/index.html"];
        let want = ["foo/index.html", "bar/foo/index.html", "foo/bar/index.html"];
        assert_eq!(paths("foo/index", &idx), want);
        // folders may be left out, in order
        let deep = ["foo/bar/goo/file.txt", "goo/foo/file.txt"];
        for q in ["foo/goo/file.txt", "foo/bar/file.txt", "bar/goo/file.txt", deep[0]] {
            assert_eq!(paths(q, &deep), [deep[0]], "{q}");
        }
        // the folder part runs over the slashes of the path (`somefb`: some/fb)
        let fb = [
            "foo/bar/index_fooBar.html",
            "fb/index_fb.html",
            "fb/some.dir/index_fbSome.html",
            "some/fb/index_someFb.html",
        ];
        assert_eq!(paths("somefb/index.html", &fb), ["some/fb/index_someFb.html"]);
        // any case in the folder; the name keeps the Go to rules
        let ui = ["ui/MainActivity.kt", "other/Main.kt"];
        assert_eq!(paths("Ui/Main", &ui), ["ui/MainActivity.kt"]);
        assert_eq!(paths("ui/mainact", &ui), ["ui/MainActivity.kt"]);
        // the slashes at both ends and `./` go, as IntelliJ: a name alone
        assert_eq!(paths("/Main", &ui), ["other/Main.kt", "ui/MainActivity.kt"]);
        assert!(paths("ui/", &ui).is_empty() && paths("Main/", &ui).is_empty());
        assert_eq!(paths("ui/../ui/Main", &ui), ["ui/MainActivity.kt"]);
        assert_eq!(paths("./ui/Main", &ui), ["ui/MainActivity.kt"]);
        assert!(paths("/", &ui).is_empty() && paths("./", &ui).is_empty());
        assert_eq!(paths("ui/./Main", &ui), ["ui/MainActivity.kt"]);
        assert_eq!(paths("ui/.", &ui), ["ui/MainActivity.kt"]);
        // a star or a space in the folder part, two slashes, past the 1000 letter cut: no fault
        assert_eq!(paths("u*/Main", &ui), ["ui/MainActivity.kt"]);
        assert_eq!(paths("ui /Main", &ui), ["ui/MainActivity.kt"]);
        assert_eq!(paths("ui//Main", &ui), ["ui/MainActivity.kt"]);
        let long = format!("{}/Main", "a".repeat(2100));
        assert!(rank_paths(&long, ui.iter().map(|p| (*p, *p)), 60).is_some());
        // a folder outside ASCII, a path outside the project (a recent file)
        assert_eq!(paths("dé/Main", &["dé/Main.kt", "ui/Main.kt"]), ["dé/Main.kt"]);
        assert_eq!(paths("pkg/Main", &["/abs/pkg/Main.kt"]), ["/abs/pkg/Main.kt"]);
        // no fault where nucleo's own case folding would differ (a final sigma)
        assert_eq!(paths("σé/Main", &["ςσé/Main.kt"]), ["ςσé/Main.kt"]);
        // a name outside ASCII keeps the file name search
        assert!(rank_paths("d/σé", ["d/ςσé.kt"].iter().map(|p| (*p, *p)), 60).is_none());
        // a long folder part keeps its order
        let long = format!("{}bar/foo/Main", "*".repeat(95));
        assert!(paths(&long, &["foo/bar/Main.kt"]).is_empty());
        // nucleo's own syntax and a backslash keep the file name search; no slash: no folder rule
        for q in ["!ui/Main", "^ui/Main", "'ui/Main", "ui/Main$", "ui\\Main", "Main"] {
            assert!(rank_paths(q, ui.iter().map(|p| (*p, *p)), 60).is_none(), "{q}");
        }
        // the folder is matched before the limit: many names alike do not hide the right one
        let many: Vec<String> = (0..100).map(|i| format!("x{i}/index.html")).collect();
        let mut all: Vec<&str> = many.iter().map(String::as_str).collect();
        all.push("want/index.html");
        let got = rank_paths("want/index", all.iter().map(|p| (*p, *p)), 5).unwrap();
        assert_eq!(got.into_iter().map(|x| x.1).collect::<Vec<_>>(), ["want/index.html"]);
    }

    #[test]
    fn go_to_search_takes_a_star_as_any_text() {
        // as Android Studio's Go to: `*` stands for any text (the earlier search found nothing)
        let found = |q, names: &[&'static str]| -> Vec<&str> {
            let mut v: Vec<_> =
                rank_by(q, names.iter(), |n| n, 10).into_iter().map(|f| *f.1).collect();
            v.sort_unstable();
            v
        };
        let names = ["DeckBuilder", "deck_view.xml", "TrayBuilder", "Deck"];
        assert_eq!(found("Deck*Builder", &names), ["DeckBuilder"]);
        assert_eq!(found("*Builder", &names), ["DeckBuilder", "TrayBuilder"]);
        assert_eq!(found("de*.xml", &names), ["deck_view.xml"]);
        // at the end, also before a space, it asks for nothing more (no end space rule)
        assert_eq!(found("Deck*", &names), ["Deck", "DeckBuilder", "deck_view.xml"]);
        assert_eq!(found("deck* ", &names), ["Deck", "DeckBuilder", "deck_view.xml"]);
        // the star Go to puts first is no space: the query keeps the any case rule of one word
        assert_eq!(found("*Deck", &names), ["Deck", "DeckBuilder", "deck_view.xml"]);
        // a space before an end `* ` stays: the name must end there; an end star takes the rest
        assert_eq!(found("deck * ", &["DeckBuilder", "mydeck"]), ["mydeck"]);
        assert_eq!(found("deck *", &["DeckBuilder", "mydeck"]), ["DeckBuilder", "mydeck"]);
        assert_eq!(found("deck*  ", &["DeckBuilder", "mydeck"]), ["mydeck"]);
        // only stars: every name, as an empty query
        assert_eq!(found("**", &names).len(), 4);
        // a capital after a star still asks for that capital (IntelliJ: `*get*A` not `getClass`)
        assert!(found("*get*A", &["getClass"]).is_empty());
        // with nucleo's own syntax a star query keeps its earlier meaning (`!test*`: no name with
        // the letters `test*` together, so `test.kt` stays)
        assert_eq!(found("!test*", &["test.kt"]), ["test.kt"]);
        // each nucleo operator with a star keeps the earlier meaning: the star is a letter, so no
        // name has it (and `!` hides none)
        for q in ["^De*", "De*$", "'De*", "De\\*", "^Deck*Builder", "Deck*Builder$"] {
            assert!(found(q, &names).is_empty(), "{q}");
        }
        assert_eq!(found("!De*", &names).len(), 4);
        // a query past the 1000 letter cut with a star: no fault
        let huge = format!("*{}*b", "a".repeat(2100));
        assert!(rank_by(&huge, names.iter(), |n| n, 10).is_empty());
        // outside ASCII: the earlier search, letters in order (a digit outside ASCII too)
        assert_eq!(found("De*\u{662}", &["Deck\u{662}", "Deck"]), ["Deck\u{662}"]);
        // IntelliJ's limit of 100 counts the stars: past it no end space rule
        let long = format!("***{} ", "a".repeat(98));
        let name = format!("{}.kt", "a".repeat(98));
        assert_eq!(rank_by(&long, [name.as_str()].into_iter(), |n| n, 10).len(), 1);
        // a name outside ASCII still needs the letters in order: one `foo` is not two
        assert_eq!(found("foo*foo", &["fooé.kt", "fooéfoo.kt"]), ["fooéfoo.kt"]);
        // completion keeps the star as a letter
        assert!(rank_names("De*", ["DeckBuilder"].into_iter(), 10).is_empty());
    }

    #[test]
    fn go_to_search_finds_any_letter_case_and_the_query_s_own_case_first() {
        // as Android Studio's Go to Class and Go to File: a capital in the query hides no name
        let names = ["TrackSwitch", "trackSwitchView", "TRACKSWITCH", "track_switch_panel.xml"];
        let found = |q, names: &[&'static str]| -> Vec<&str> {
            rank_by(q, names.iter(), |n| n, 10).into_iter().map(|f| *f.1).collect()
        };
        let all = found("TrackSwitch", &names);
        assert_eq!((all[0], all.len()), (names[0], 4), "{all:?}");
        let mut all = found("cDeck", &["cardDeckView", "CardDeck"]);
        all.sort_unstable();
        assert_eq!(all, ["CardDeck", "cardDeckView"]);
        // written as the query is, before a full name in another case
        assert_eq!(found("deck", &["Deck", "deck_tray"]), ["deck_tray", "Deck"]);
        // a capital asks for a word start: camel humps before a name that only has the letters
        assert_eq!(found("TS", &["tsmap.txt", "TileStack.kt"]), ["TileStack.kt", "tsmap.txt"]);
        // the hump is looked for from the left, past a letter that is not a word start
        assert_eq!(found("TS", &["tsTable", "TileStack"]), ["TileStack", "tsTable"]);
        // inside a run of capitals a capital is no word start
        assert_eq!(found("TS", &["TRACKSWITCH", "TileStack"]), ["TileStack"]);
        // a capital after capitals starts a word when a lowercase letter follows
        assert_eq!(found("SA", &["sache.txt", "SDKAdapter.kt"]), ["SDKAdapter.kt", "sache.txt"]);
        // a hump the walk jumps over counts against the name
        assert_eq!(found("UIB", &["UInAxBox", "UserIconBoxView"]), ["UserIconBoxView", "UInAxBox"]);
        // a hump the rest of the query cannot follow does not count
        assert_eq!(found("PAR", &["partApi", "parseArticle"]), ["parseArticle", "partApi"]);
        // a query with a capital keeps only names it can be cut into, pieces after the first on
        // word starts; inside a piece any case fits, the humps come first
        let all = found("mAct", &["Mact", "MainActivity", "macTable"]);
        assert_eq!((all[0], all.len()), ("MainActivity", 3), "{all:?}");
        assert_eq!(found("cDeck", &["Cdeck", "CardDeck"]), ["CardDeck", "Cdeck"]);
        // a capital starts a piece inside a word only on a capital
        assert_eq!(found("MAl", &["Xmal", "MyAlpha"]), ["MyAlpha"]);
        // a capital only at the start: a lowercase letter may start a piece
        assert_eq!(found("Of", &["Open file"]), ["Open file"]);
        // after two query digits a piece does not jump over another digit
        assert_eq!(found("V12", &["v102", "View12"]), ["View12"]);
        // a capital before a non-ASCII lowercase letter starts a word
        assert_eq!(found("PB", &["PDFB\u{fc}cher"]), ["PDFB\u{fc}cher"]);
        // a separator in the query: still pieces (`.kt` does not let `s` start one)
        assert_eq!(found("PS.kt", &["Pass.kt", "PlayState.kt"]), ["PlayState.kt"]);
        // a letter after punctuation outside ASCII starts a word
        assert_eq!(found("Fb", &["Foo\u{2013}bar.kt"]), ["Foo\u{2013}bar.kt"]);
        // a hump is the query's own capital (`my_app` has none for `MA`)
        let all = found("MA", &["my_app.xml", "MainActivity.kt"]);
        assert_eq!(all, ["MainActivity.kt", "my_app.xml"]);
        assert_eq!((humps("MA", "my_app.xml"), humps("MA", "MainActivity.kt")), (0, 600));
        // every own capital counts, also inside a run of capitals
        assert_eq!((humps("XML", "MyXMLParser"), humps("XML", "XmlView")), (900, 300));
        assert_eq!(found("XML", &["XmlView", "MyXMLParser"]), ["MyXMLParser", "XmlView"]);
        // words of a query keep their order
        let all = found("main activity", &["activity_main.xml", "MainActivity.kt"]);
        assert_eq!(all, ["MainActivity.kt"]);
        // punctuation outside ASCII is a skipped hump; a number sign that is no digit is no letter
        assert_eq!(humps("FB", "Foo\u{2014}Bar.kt"), 500);
        assert_eq!(found("Fb", &["Foo\u{b2}bar.kt"]), ["Foo\u{b2}bar.kt"]);
        // each separator the walk jumps over is a skipped hump
        assert_eq!(humps("FB", "Foo__Bar"), 400);
        assert_eq!(found("PlA", &["pleasantDayStay", "plainArea"]), ["plainArea"]);
        assert_eq!(found("PDS", &["pleasantDayStay", "pdsx"]), ["pleasantDayStay", "pdsx"]);
        // a lowercase letter starts no later piece in a query with both cases
        assert!(found("cardDv", &["cardDeckview", "cardDeckView"]).is_empty());
        // pieces after the first start at a word start
        assert_eq!(found("PS", &["pass", "PlayState"]), ["PlayState"]);
        // names with a non-ASCII letter keep the same rule
        assert_eq!(found("NL", &["New Kotlin file\u{2026}", "NewLine"]), ["NewLine"]);
        assert_eq!(found("PS", &["pass\u{e9}set.kt", "PlayState"]), ["PlayState"]);
        // after a separator in the query a letter still needs a word start (IntelliJ
        // `indexOfWordStart`)
        assert_eq!(found("F_bar", &["Foo_toolbar", "Foo_bar"]), ["Foo_bar"]);
        // a digit starts a word, a separator starts a piece
        assert_eq!(found("V2", &["ViewPager2"]), ["ViewPager2"]);
        assert_eq!(found("F_BAR", &["FOO_BAR"]), ["FOO_BAR"]);
        // a first piece inside a word needs 3 letters, or the whole query
        assert_eq!(found("MA", &["HomeActivity", "MyAlert"]), ["MyAlert"]);
        assert_eq!(found("MAL", &["SmallAlert"]), ["SmallAlert"]);
        // nucleo's own syntax keeps its meaning with a space at the end (`Foo$` with a capital:
        // docs/known-search-issues.md)
        assert_eq!(found("foo$ ", &["MyFoo"]), ["MyFoo"]);
        assert_eq!(found("foo !test ", &["foobar"]), ["foobar"]);
        assert_eq!(found("New\\ File", &["New File"]), ["New File"]);
        // a query is cut at 1000 letters (no typed query is longer): nucleo's score cannot overflow
        for c in ["A", "a"] {
            let (q, n) = (c.repeat(2521), c.repeat(2521));
            assert_eq!(rank_by(&q, [n.as_str()].iter(), |n| n, 10).len(), 1);
        }
        // a query with a capital that is not one word keeps the earlier case rule: no name that
        // search hid (`Main Activity`: not `MainInactivity`, `File `: not `fileName`, `User$VH`,
        // nucleo's `'` and `!`, a query of 100 letters); one word still finds both
        assert!(found("Main Activity", &["MainInactivity"]).is_empty());
        assert!(found("File ", &["fileName"]).is_empty());
        assert!(found("User$VH", &["User$Viewholder"]).is_empty());
        assert_eq!(found("'12A", &["x12A"]), ["x12A"]);
        assert!(found("x !12A", &["x12A"]).is_empty());
        let (q, n) = (format!("AbC{}", "d".repeat(97)), format!("xabc{}", "d".repeat(97)));
        assert!(rank_by(&q, [n.as_str()].iter(), |n| n, 10).is_empty());
        let (q, n) = (format!("A{}", "b".repeat(99)), format!("xa{}", "b".repeat(99)));
        assert!(rank_by(&q, [n.as_str()].iter(), |n| n, 10).is_empty());
        assert_eq!(found("File", &["fileName", "FileName"]).len(), 2);
        // past 100 letters no word order either (IntelliJ), as the earlier search
        let n = format!("a b{}.pdf", "c".repeat(100));
        assert_eq!(rank_by(&format!("{n} f"), [n.as_str()].iter(), |n| n, 10).len(), 1);
        // a `$` inside a word is a name (`User$ViewHolder`), not nucleo syntax: space rule kept
        assert!(found("user$view ", &["User$ViewHolder.class"]).is_empty());
        assert!(found("it's ", &["it'sMine"]).is_empty());
        // a query or a name outside ASCII: the earlier search, unchanged (`Mf` finds the Hindi or
        // kana name, `FB` and the Cyrillic `КТ` stay case sensitive; an ASCII name in any case)
        let hindi = "My\u{939}\u{93f}\u{902}\u{926}\u{940}file.kt";
        assert_eq!(found("Mf", &[hindi, "My\u{30ab}\u{30ca}file.kt"]).len(), 2);
        assert!(found("FB", &["Foo\u{662}bar.kt"]).is_empty());
        let contact = "\u{43a}\u{43e}\u{43d}\u{442}\u{430}\u{43a}\u{442}.kt";
        assert!(found("\u{41a}\u{422}", &[contact]).is_empty());
        assert_eq!(found("Mf", &[hindi, "xmf.kt"]).len(), 2);
        // 99 letters and a space are past IntelliJ's 100 (with its `*`): no space rule at the end
        let (q, n) = (format!("{}c ", "Ab".repeat(49)), format!("{}c.java", "Ab".repeat(49)));
        assert_eq!(rank_by(&q, [n.as_str()].iter(), |n| n, 10).len(), 1);
        // the class list too
        let mut i = Index::default();
        i.update(Path::new("/p/CardDeck.kt"), "package p\nclass CardDeck\n");
        let hits = i.search("cDeck", true, 10).into_iter().map(|h| h.name);
        assert_eq!(hits.collect::<Vec<_>>(), ["CardDeck"]);
        // completion keeps its rule: a capital in the prefix matches a capital
        let names = rank_names("Tr", ["Track", "train"].into_iter(), 10);
        assert_eq!(names.iter().map(|n| n.1).collect::<Vec<_>>(), ["Track"]);
        let names = rank_names("ArrLst", ["ArrayList"].into_iter(), 10);
        assert_eq!(names.iter().map(|n| n.1).collect::<Vec<_>>(), ["ArrayList"]);
        // and its order: an exact name in any case before a longer one
        let names = rank_names("view", ["view01", "View"].into_iter(), 1);
        assert_eq!(names.iter().map(|n| n.1).collect::<Vec<_>>(), ["View"]);
    }

    #[test]
    fn equal_hits_stay_in_the_order_given_and_names_of_a_map_are_sorted() {
        let names = ["Zed.kt", "Abc.kt", "Mid.kt"];
        let found = rank_by("kt", names.iter(), |n| n, 2);
        assert_eq!(found.iter().map(|f| *f.1).collect::<Vec<_>>(), names[..2], "as given");
        let found = rank_names("kt", names.into_iter(), 2);
        assert_eq!(found.iter().map(|f| f.1).collect::<Vec<_>>(), ["Abc.kt", "Mid.kt"]);
    }

    #[test]
    fn a_change_queued_while_changes_apply_does_not_wait_for_them() {
        let shared = Shared::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let inner = shared.clone();
        std::thread::spawn(move || {
            let again = inner.clone();
            // a change that queues another while it runs (the editor queueing during a flush)
            inner.change(move |_| again.change(|i| i.generation += 100));
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok(),
            "queueing waited for the changes being applied"
        );
        shared.settle();
        assert!(
            shared.read().generation >= 100,
            "the second change went in too"
        );
    }

    #[test]
    fn a_change_that_panics_leaves_the_ones_queued_after_it() {
        let shared = Shared::default();
        // a reader holds the index: the changes queue up
        let reading = shared.read();
        shared.change(|_| panic!("a bug in a change"));
        shared.update(Path::new("/p/A.kt"), "package a\nclass A\n");
        drop(reading);
        shared.settle();
        assert_eq!(shared.read().named("A").count(), 1);
    }

    #[test]
    fn a_file_change_that_fails_halfway_leaves_nothing_of_that_file() {
        let shared = Shared::default();
        shared.update(Path::new("/p/A.kt"), "package a\nclass A\n");
        let reading = shared.read();
        // a change of B that dies after putting in one of B's names
        let b = PathBuf::from("/p/B.kt");
        shared.queue(
            Of::File(b.clone()),
            Box::new(move |i: &mut Index| {
                i.by_name
                    .entry("B".into())
                    .or_default()
                    .push((Arc::from(b.as_path()), 0));
                panic!("cut short");
            }),
        );
        drop(reading);
        shared.settle();
        assert_eq!(shared.read().named("B").count(), 0, "lookups skip it");
        assert!(shared.rescan_due(), "the worker rebuilds the names");
        shared.rescan();
        shared.settle();
        let i = shared.read();
        assert_eq!(i.named("A").count(), 1, "other files stay");
        assert!(
            !i.by_name.contains_key("B"),
            "a name of a file not in the index"
        );
    }

    #[test]
    fn a_failed_change_leaves_the_rebuild_of_the_names_to_the_worker() {
        let shared = Shared::default();
        shared.update(Path::new("/p/A.kt"), "package a\nclass A\n");
        let reading = shared.read();
        shared.change(|i| {
            i.by_name
                .entry("Z".into())
                .or_default()
                .push((Arc::from(Path::new("/p/Z.kt")), 0));
            panic!("cut short");
        });
        drop(reading);
        // the flush (the editor's, maybe) only notes it
        shared.settle();
        assert!(
            shared.read().by_name.contains_key("Z"),
            "not rebuilt in the flush"
        );
        assert!(shared.rescan_due());
        shared.rescan();
        shared.settle();
        assert!(
            !shared.read().by_name.contains_key("Z"),
            "rebuilt by the worker"
        );
        assert!(!shared.rescan_due());
    }

    #[test]
    fn a_rebuild_of_the_names_that_fails_keeps_the_files_and_their_names() {
        let shared = Shared::default();
        shared.update(Path::new("/p/A.kt"), "package a\nclass A\n");
        shared.update(Path::new("/p/B.kt"), "package a\nclass B\n");
        test_hooks::PANIC_ON_INSERT.set(true);
        // a change of no one file fails, and so does the rebuild after it
        shared.change(|_| panic!("cut short"));
        shared.settle();
        shared.rescan();
        shared.settle();
        test_hooks::PANIC_ON_INSERT.set(false);
        let i = shared.read();
        assert_eq!(i.named("A").count(), 1);
        assert_eq!(i.named("B").count(), 1);
    }

    #[test]
    fn a_name_left_behind_never_points_at_another_declaration() {
        let shared = Shared::default();
        shared.update(Path::new("/p/A.kt"), "package a\nclass A\n");
        // a dangling "Z" at A.kt's first declaration, which is A
        shared.change(|i| {
            i.by_name
                .entry("Z".into())
                .or_default()
                .push((Arc::from(Path::new("/p/A.kt")), 0));
        });
        shared.settle();
        assert_eq!(shared.read().named("Z").count(), 0);
    }

    #[test]
    fn a_file_waiting_to_be_read_again_is_not_read_into_the_next_index() {
        let shared = Shared::default();
        let b = on_disk("rescan-set", "package a\nclass B\n");
        fail_change_of(&shared, &b);
        // another project opens before the worker reads B again
        shared.set(Index::default());
        shared.settle();
        shared.rescan();
        shared.settle();
        let _ = std::fs::remove_dir_all(b.parent().unwrap());
        assert_eq!(shared.read().named("B").count(), 0);
    }

    #[test]
    fn a_file_read_again_after_another_index_was_set_stays_out_of_it() {
        let shared = Shared::default();
        let b = on_disk("rescan-set-late", "package a\nclass B\n");
        fail_change_of(&shared, &b);
        // the new index goes in while the worker reads B again from disk
        let other = shared.clone();
        test_hooks::WHILE_READING_AGAIN.set(Some(Box::new(move || {
            other.set(Index::default());
            other.settle();
        })));
        shared.rescan();
        shared.settle();
        let _ = std::fs::remove_dir_all(b.parent().unwrap());
        assert_eq!(shared.read().named("B").count(), 0);
    }

    #[test]
    fn queueing_never_waits_for_a_flush_that_takes_the_editors_priority() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let shared = Shared::default();
        let reading = shared.read();
        shared.change(|_| {});
        drop(reading);
        let (entered_tx, entered) = channel();
        let (go, go_rx) = channel();
        let inner = shared.clone();
        let flusher = std::thread::spawn(move || {
            test_hooks::BOOST_GATE.set(Some((entered_tx, go_rx)));
            inner.flush()
        });
        entered.recv_timeout(Duration::from_secs(10)).unwrap();
        // the flusher is taking the editor's priority: queueing goes on meanwhile
        let (done_tx, done) = channel();
        let q = shared.clone();
        std::thread::spawn(move || {
            q.change(|i| i.generation += 50);
            let _ = done_tx.send(());
        });
        let queued = done.recv_timeout(Duration::from_secs(10));
        let _ = go.send(());
        flusher.join().unwrap();
        assert!(queued.is_ok(), "queueing waited for the flush");
        shared.settle();
        assert!(shared.read().generation >= 50);
    }

    #[test]
    fn a_thread_that_cannot_take_the_editors_priority_wakes_the_editor() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let shared = Shared::default();
        let woke = Arc::new(AtomicUsize::new(0));
        let w = woke.clone();
        shared.on_wake(move || {
            w.fetch_add(1, Ordering::SeqCst);
        });
        test_hooks::NO_BOOST.set(true);
        shared.change(|i| i.generation += 7);
        test_hooks::NO_BOOST.set(false);
        assert_eq!(woke.load(Ordering::SeqCst), 1);
        assert_eq!(shared.read().generation, 0, "left for the editor");
        assert!(shared.flush());
        assert_eq!(shared.read().generation, 7);
    }

    #[test]
    fn a_thread_niced_past_the_editor_is_below_it_and_a_niced_process_is_not() {
        assert!(below_the_editor(10, 0), "the worker");
        assert!(
            !below_the_editor(5, 5),
            "the editor of a process started with nice 5"
        );
        assert!(!below_the_editor(0, 0));
    }

    /// A file on disk with `text`, in its own folder (removed by the caller).
    fn on_disk(name: &str, text: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("droid-lite-index-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("B.kt");
        std::fs::write(&p, text).unwrap();
        p
    }

    fn fail_change_of(shared: &Shared, p: &Path) {
        shared.fail_change_of(p);
    }

    #[test]
    fn a_file_a_failed_change_took_out_comes_back_from_disk_on_rescan() {
        let shared = Shared::default();
        let b = on_disk("rescan", "package a\nclass B\n");
        fail_change_of(&shared, &b);
        assert_eq!(shared.read().named("B").count(), 0, "taken out");
        assert!(shared.rescan_due());
        shared.rescan();
        shared.settle();
        let _ = std::fs::remove_dir_all(b.parent().unwrap());
        assert!(!shared.rescan_due());
        assert_eq!(shared.read().named("B").count(), 1, "read again from disk");
    }

    #[test]
    fn a_rescan_never_replaces_a_newer_change_of_the_file() {
        let shared = Shared::default();
        let b = on_disk("rescan-newer", "package a\nclass B\n");
        fail_change_of(&shared, &b);
        // the tab's newer text went in before the worker read the disk
        shared.update(&b, "package a\nclass Typed\n");
        shared.rescan();
        shared.settle();
        let _ = std::fs::remove_dir_all(b.parent().unwrap());
        let i = shared.read();
        assert_eq!(i.named("Typed").count(), 1);
        assert_eq!(i.named("B").count(), 0, "the disk's older text stayed out");
    }

    #[test]
    fn a_failed_change_of_one_file_takes_out_only_its_own_names_until_the_rebuild() {
        let shared = Shared::default();
        let a = PathBuf::from("/p/A.kt");
        shared.update(&a, "package a\nclass A\n");
        shared.update(Path::new("/p/C.kt"), "package a\nclass C\n");
        let q = a.clone();
        shared.queue(
            Of::File(a.clone()),
            Box::new(move |i: &mut Index| {
                i.by_name
                    .entry("Z".into())
                    .or_default()
                    .push((Arc::from(q.as_path()), 0));
                panic!("cut short");
            }),
        );
        shared.settle();
        {
            let i = shared.read();
            assert!(!i.by_name.contains_key("A"), "its own names are out");
            assert!(i.by_name.contains_key("Z"), "no scan of every name in the flush");
            assert_eq!(i.named("Z").count(), 0, "lookups skip it");
            assert_eq!(i.named("C").count(), 1);
        }
        shared.rescan();
        shared.settle();
        assert!(!shared.read().by_name.contains_key("Z"), "the rebuild drops it");
    }

    #[test]
    fn a_file_put_back_after_its_change_failed_halfway_has_each_name_once() {
        let shared = Shared::default();
        let b = PathBuf::from("/p/B.kt");
        let reading = shared.read();
        let q = b.clone();
        shared.queue(
            Of::File(b.clone()),
            Box::new(move |i: &mut Index| {
                i.by_name
                    .entry("B".into())
                    .or_default()
                    .push((Arc::from(q.as_path()), 0));
                panic!("cut short");
            }),
        );
        drop(reading);
        shared.settle();
        // the tab's text goes in before the worker rebuilds the names
        shared.update(&b, "package a\nclass B\n");
        assert_eq!(shared.read().named("B").count(), 1);
    }

    #[test]
    fn a_rebuild_of_the_names_lost_to_a_newer_change_waits_before_the_next() {
        // a stopped clock: a slow run never ends the pause between the steps
        test_hooks::CLOCK.set(Some(std::time::Instant::now()));
        let shared = Shared::default();
        shared.update(Path::new("/p/A.kt"), "package a\nclass A\n");
        shared.change(|_| panic!("cut short"));
        shared.settle();
        // typing changes the index while the worker rebuilds
        let typing = shared.clone();
        test_hooks::WHILE_REBUILDING.set(Some(Box::new(move || {
            typing.update(Path::new("/p/B.kt"), "package a\nclass B\n")
        })));
        shared.rescan();
        shared.settle();
        assert!(!shared.rescan_due(), "not again on the next frame");
        assert!(shared.repair_wait().is_some());
        shared.skip_repair_wait();
        assert!(shared.rescan_due(), "again after the pause");
        shared.rescan();
        shared.settle();
        assert!(!shared.rescan_due(), "done");
        assert_eq!(shared.read().named("B").count(), 1);
    }

    #[test]
    fn the_pause_after_a_lost_rebuild_of_the_names_runs_on_the_injected_clock() {
        let start = std::time::Instant::now();
        test_hooks::CLOCK.set(Some(start));
        let shared = Shared::default();
        shared.update(Path::new("/p/A.kt"), "package a\nclass A\n");
        shared.change(|_| panic!("cut short"));
        shared.settle();
        let typing = shared.clone();
        test_hooks::WHILE_REBUILDING.set(Some(Box::new(move || {
            typing.update(Path::new("/p/B.kt"), "package a\nclass B\n")
        })));
        shared.rescan();
        shared.settle();
        assert_eq!(shared.repair_wait(), Some(REPAIR_PAUSE), "none of it passed");
        let ms = std::time::Duration::from_millis(1);
        test_hooks::CLOCK.set(Some(start + REPAIR_PAUSE - ms));
        assert!(!shared.rescan_due(), "1 ms before its end");
        test_hooks::CLOCK.set(Some(start + REPAIR_PAUSE + ms));
        assert!(shared.rescan_due(), "after it");
    }

    #[test]
    fn a_rebuild_of_the_names_that_fails_is_tried_once_more_after_a_pause() {
        test_hooks::CLOCK.set(Some(std::time::Instant::now()));
        let shared = Shared::default();
        shared.update(Path::new("/p/A.kt"), "package a\nclass A\n");
        test_hooks::PANIC_ON_INSERT.set(true);
        shared.change(|_| panic!("cut short"));
        shared.settle();
        shared.rescan();
        assert!(!shared.rescan_due(), "not again at once");
        shared.skip_repair_wait();
        assert!(shared.rescan_due(), "once more after the pause");
        shared.rescan();
        shared.skip_repair_wait();
        test_hooks::PANIC_ON_INSERT.set(false);
        assert!(!shared.rescan_due(), "then left");
        assert_eq!(shared.read().named("A").count(), 1);
    }

    #[test]
    fn another_index_set_leaves_no_rebuild_of_the_names_due() {
        let shared = Shared::default();
        shared.change(|_| panic!("cut short"));
        shared.settle();
        assert!(shared.rescan_due());
        shared.set(Index::default());
        shared.settle();
        assert!(!shared.rescan_due());
    }

    #[test]
    fn a_failed_change_of_no_one_file_leaves_no_name_without_its_file() {
        let shared = Shared::default();
        shared.update(Path::new("/p/A.kt"), "package a\nclass A\n");
        let since = shared.read().generation;
        let reading = shared.read();
        shared.change(|i| {
            i.by_name
                .entry("Z".into())
                .or_default()
                .push((Arc::from(Path::new("/p/Z.kt")), 0));
            panic!("cut short");
        });
        drop(reading);
        shared.settle();
        shared.rescan();
        shared.settle();
        let i = shared.read();
        assert!(
            !i.by_name.contains_key("Z"),
            "a name of a file not in the index"
        );
        assert_eq!(i.named("A").count(), 1, "the files stay");
        assert!(
            i.changed_since(since).is_none(),
            "what changed cannot be told: cached results are worked out again"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_thread_below_the_editor_applies_changes_at_the_editors_priority() {
        let shared = Shared::default();
        let reading = shared.read();
        let (tx, rx) = std::sync::mpsc::channel();
        let class = || {
            let mut class = libc::qos_class_t::QOS_CLASS_UNSPECIFIED;
            let mut rel = 0;
            unsafe {
                libc::pthread_get_qos_class_np(libc::pthread_self(), &mut class, &mut rel);
            }
            class as u32
        };
        shared.change(move |_| {
            let _ = tx.send(class());
        });
        drop(reading);
        let inner = shared.clone();
        let after = std::thread::spawn(move || {
            unsafe {
                libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
            }
            assert!(inner.flush());
            class()
        })
        .join()
        .unwrap();
        let utility = libc::qos_class_t::QOS_CLASS_UTILITY as u32;
        assert_eq!(
            rx.try_recv(),
            Ok(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE as u32),
            "under the write lock"
        );
        assert_eq!(after, utility, "back below the editor after it");
    }

    #[test]
    fn update_reads_symbols_before_queueing_never_under_the_lock() {
        let shared = Shared::default();
        let scans = || crate::kotlin::SCANS.with(|n| n.get());
        let p = Path::new("/p/A.kt");
        // a reader holds the index: a change can only queue
        let reading = shared.read();
        let before = scans();
        shared.update(p, "package a\nclass A\n");
        assert_eq!(
            scans(),
            before + 1,
            "read while the index could not be changed"
        );
        drop(reading);
        shared.settle();
        assert_eq!(scans(), before + 1, "putting it in reads nothing again");
        shared.update(Path::new("/p/notes.txt"), "class B\n");
        shared.settle();
        assert_eq!(shared.read().named("A").count(), 1);
        assert!(
            !shared.read().files.contains_key(Path::new("/p/notes.txt")),
            "not code"
        );
    }

    #[test]
    fn a_replaced_index_tells_nothing_about_changes_since_the_old_one() {
        let shared = Shared::default();
        let mut a = Index::default();
        a.update(Path::new("/p/A.kt"), "package a\nclass A\n");
        shared.set(a);
        shared.settle();
        let old = shared.read().generation;
        assert_eq!(shared.read().changed_since(old).map(|c| c.len()), Some(0));
        let mut b = Index::default();
        b.update(Path::new("/q/B.kt"), "package b\nclass B\n");
        shared.set(b);
        shared.settle();
        let now = shared.read().generation;
        assert!(now > old, "generations keep counting across a swap");
        assert!(shared.read().changed_since(old).is_none());
        assert_eq!(shared.read().changed_since(now).map(|c| c.len()), Some(0));
        shared.change(|i| i.update(Path::new("/q/B.kt"), "package b\nclass B2\n"));
        shared.settle();
        let changed = shared.read().changed_since(now).unwrap();
        assert!(!changed.is_empty() && changed.iter().all(|p| **p == *Path::new("/q/B.kt")));
    }

    #[test]
    fn pairs_expect_and_actual_across_source_sets() {
        let mut idx = Index::default();
        let common = PathBuf::from("/p/shared/src/commonMain/kotlin/a/Platform.kt");
        let android = PathBuf::from("/p/shared/src/androidMain/kotlin/a/Platform.android.kt");
        let ios = PathBuf::from("/p/shared/src/iosMain/kotlin/a/Platform.ios.kt");
        let other = PathBuf::from("/p/shared/src/androidMain/kotlin/b/Platform.kt");
        idx.update(&common, "package a\nexpect fun platformName(): String\nexpect class Clock {\n    fun now(): Long\n}\n");
        idx.update(&android, "package a\nactual fun platformName(): String = \"Android\"\nactual class Clock {\n    actual fun now(): Long = 0\n}\n");
        idx.update(
            &ios,
            "package a\nactual fun platformName(): String = \"iOS\"\n",
        );
        // same name, other package: not an actual of a.platformName
        idx.update(
            &other,
            "package b\nactual fun platformName(): String = \"x\"\n",
        );
        let decl = |p: &Path, name: &str| {
            let f = &idx.files[p];
            (f, f.decls.iter().find(|d| &*d.name == name).unwrap())
        };
        let (f, d) = decl(&common, "platformName");
        let sets: Vec<String> = idx
            .counterparts(&common, f, d)
            .iter()
            .map(|h| h.detail.split(" · ").next().unwrap().to_string())
            .collect();
        assert_eq!(sets, ["androidMain", "iosMain"]);
        let (f, d) = decl(&ios, "platformName");
        let back = idx.counterparts(&ios, f, d);
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].path, common);
        // a member of an `expect class` has no modifier of its own
        let (f, d) = decl(&common, "now");
        assert_eq!(kmp_role(f, d), Some("expect"));
        assert_eq!(idx.counterparts(&common, f, d)[0].path, android);
        // a plain declaration has none
        let (f, d) = decl(&common, "Clock");
        assert_eq!(idx.counterparts(&common, f, d).len(), 1);
    }

    #[test]
    fn a_variable_named_actual_is_not_a_modifier() {
        // `actual` read by a property, then another declaration: still not a modifier of `t`
        let f = crate::kotlin::scan(
            "class T {\n    val expected = 1\n    val actual = 2\n    val copy = actual\n    fun t() { assertEquals(expected, actual) }\n}\n",
        );
        let names: Vec<&str> = f.decls.iter().map(|d| &*d.name).collect();
        assert!(
            names.contains(&"actual") && names.contains(&"expected"),
            "{names:?}"
        );
        assert!(f.decls.iter().all(|d| d.modifiers.is_empty()));
        // an enum entry named `actual` stays an entry
        let e = crate::kotlin::scan(
            "enum class Match {\n    expected,\n    actual\n}\nfun after() {}\n",
        );
        let names: Vec<&str> = e.decls.iter().map(|d| &*d.name).collect();
        assert!(names.contains(&"actual"), "{names:?}");
        assert!(
            e.decls
                .iter()
                .filter(|d| matches!(&*d.name, "actual" | "after"))
                .all(|d| d.modifiers.is_empty()),
            "{names:?}"
        );
    }

    #[test]
    fn files_scanned_together_share_repeated_strings() {
        let dir = std::env::temp_dir().join(format!("droid-lite-share-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = "package a\nimport androidx.compose.runtime.Composable\nclass A {\n    private fun f() {}\n}\n";
        // enough files that the first two go to the same worker (64 files, at most 32 workers)
        let files: Vec<PathBuf> = (0..64)
            .map(|i| {
                let p = dir.join(format!("F{i}.kt"));
                std::fs::write(&p, src.replace("class A", &format!("class A{i}"))).unwrap();
                p
            })
            .collect();
        let idx = Index::build(&files);
        let (a, b) = (&files[0], &files[1]);
        let (fa, fb) = (&idx.files[a], &idx.files[b]);
        assert!(
            std::sync::Arc::ptr_eq(&fa.imports[0], &fb.imports[0]),
            "one copy of the import"
        );
        let m =
            |f: &FileSyms| f.decls.iter().find(|d| &*d.name == "f").unwrap().modifiers[0].clone();
        assert!(
            std::sync::Arc::ptr_eq(&m(fa), &m(fb)),
            "one copy of `private`"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn index() -> Index {
        let mut i = Index::default();
        i.update(Path::new("/p/ui/Card.kt"), "package com.ui\nimport com.data.User\n@Composable\nfun UserCard(user: User) {}\nclass CardState\n");
        i.update(
            Path::new("/p/data/User.kt"),
            "package com.data\ndata class User(val name: String)\nclass UserRepository\n",
        );
        i.update(
            Path::new("/p/other/User.kt"),
            "package com.other\nclass User\n",
        );
        i
    }

    #[test]
    fn other_case_reads_the_query_as_rank_does() {
        let (z, a) = ("yZ\u{e9}", "YA\u{e9}");
        // a star is any text (`y*`, `*y`), `* ` at the end goes
        for q in ["y", "y*", "*y", "y**", "*y*"] {
            assert!(!other_case(q, false, z) && other_case(q, false, a), "{q}");
        }
        // the space stays for a name outside ASCII, goes for an ASCII one (`y * ` is `y `)
        for q in ["y ", "y * "] {
            assert!(other_case(q, false, z) && other_case(q, false, a), "{q}");
            assert!(!other_case(q, false, "yb") && other_case(q, false, "Yb"), "{q}");
        }
        // a query outside ASCII against an ASCII name, a space kept
        assert!(other_case("\u{e9} ", false, "\u{e9}x") && !other_case("\u{e9}", false, "\u{e9}x"));
        // only the first 1000 characters count
        let long = "y".repeat(1001);
        assert!(!other_case(&long, false, &long[..1000]));
        // a qualified list ranks the part after the last `.` or `#`, `@` dropped
        for q in ["ui.y", "ui#y", "@ui.y", "a.b.y*"] {
            assert!(!other_case(q, true, z) && other_case(q, true, a), "{q}");
            assert!(other_case(q, false, z), "{q}");
        }
        // not a qualified list: nucleo's syntax, an empty or non-ASCII last part
        assert!(other_case("ui.y$", true, z) && other_case("ui.", true, z) && other_case("y.\u{e9}", true, "\u{e9}"));
    }

    #[test]
    fn go_to_orders_items_of_one_name_as_android_studio() {
        let hit = |h: Hit| {
            let package = h.detail.split_whitespace().nth(1).unwrap_or("").to_string();
            format!("{package} {}", h.path.display())
        };
        let mut i = Index::default();
        // the path order (/a before /z) against the qualified name (alpha before beta)
        i.update(Path::new("/p/z/W.kt"), "package alpha\nclass Widget\n");
        i.update(Path::new("/p/a/W.kt"), "package beta\nclass Widget\n");
        let qualified = i.find("Widget", true, 10, true, &|_| Near::default());
        for v in [i.search("Widget", true, 10), qualified] {
            let v: Vec<_> = v.into_iter().map(hit).collect();
            assert_eq!(v, ["alpha /p/z/W.kt", "beta /p/a/W.kt"]);
        }
        // equal scores of other names: by name, not by path or qualified name
        i.update(Path::new("/p/a/X.kt"), "package z\nclass Xaa\n");
        i.update(Path::new("/p/0/X.kt"), "package a\nclass Xab\n");
        let v: Vec<_> = i.search("xa", true, 10).into_iter().map(|h| h.name).collect();
        assert_eq!(v, ["Xaa", "Xab"]);
        // the qualified name has the containing class: n.B.Wid before n.Z.Wid
        i.update(Path::new("/p/0/N.kt"), "package n\nclass Z {\n    class Wid\n}\n");
        i.update(Path::new("/p/1/N.kt"), "package n\nclass B {\n    class Wid\n}\n");
        let v = i.find("Wid", true, 10, true, &|_| Near::default());
        let v: Vec<_> = v.into_iter().filter(|h| h.name == "Wid").map(|h| h.path).collect();
        assert_eq!(v, [Path::new("/p/1/N.kt"), Path::new("/p/0/N.kt")]);
        // the qualified name with its dots and without empty parts: a.Widget, p.a.b.Widget (the
        // name is part of it), p.a.Widget, p.Widget (`.` before `a`), pa.Widget, Widget
        let packages = ["p.a", "p.a.b", "p", "pa", "", "a"];
        for (n, p) in packages.iter().enumerate() {
            let text = format!("package {p}\nclass Widget\n").replace("package \n", "");
            i.update(&PathBuf::from(format!("/u/{n}/W.kt")), &text);
        }
        let v = i.find("Widget", true, 30, true, &|_| Near::default());
        let v: Vec<_> = v.into_iter().map(|h| h.path).filter(|p| p.starts_with("/u")).collect();
        let want = [5, 1, 0, 2, 3, 4].map(|n| PathBuf::from(format!("/u/{n}/W.kt")));
        assert_eq!(v, want);
        // the separators as `\0`: p.A.Widget before p.`A-B`.Widget, `p.a` before p.`p-a` (the
        // path the other way)
        i.update(Path::new("/s/z/A.kt"), "package p\nclass A {\n    class Widget\n}\n");
        i.update(Path::new("/s/a/B.kt"), "package p\nclass `A-B` {\n    class Widget\n}\n");
        i.update(Path::new("/s/y/C.kt"), "package p.a\nclass Wx\n");
        i.update(Path::new("/s/b/D.kt"), "package `p-a`\nclass Wx\n");
        i.update(Path::new("/s/z/N.kt"), "package p\nclass A { class Z { class Nw } }\n");
        i.update(Path::new("/s/a/N.kt"), "package p\nclass B { class Y { class Nw } }\n");
        let under = |q: &str| -> Vec<PathBuf> {
            let v = i.find(q, true, 40, true, &|_| Near::default()).into_iter();
            v.map(|h| h.path).filter(|p| p.starts_with("/s")).collect()
        };
        assert_eq!(under("Widget"), ["/s/z/A.kt", "/s/a/B.kt"].map(PathBuf::from));
        assert_eq!(under("Wx"), ["/s/y/C.kt", "/s/b/D.kt"].map(PathBuf::from));
        // every outer class: p.A.Z.Widget before p.B.Y.Widget (only the innermost: `Y` before `Z`)
        assert_eq!(under("Nw"), ["/s/z/N.kt", "/s/a/N.kt"].map(PathBuf::from));
        // an escaped name without its backticks: p.A.Widget before p.`Z`.Widget (the path the
        // other way)
        i.update(Path::new("/b/z/A.kt"), "package p\nclass A {\n    class Widget\n}\n");
        i.update(Path::new("/b/a/Z.kt"), "package p\nclass `Z` {\n    class Widget\n}\n");
        let v = i.find("Widget", true, 40, true, &|_| Near::default());
        let v: Vec<_> = v.into_iter().map(|h| h.path).filter(|p| p.starts_with("/b")).collect();
        assert_eq!(v, ["/b/z/A.kt", "/b/a/Z.kt"].map(PathBuf::from));
        // one qualified name in 8 files, equally near: by path (else the map's own order)
        let dup: Vec<_> = (0..8).map(|n| PathBuf::from(format!("/q/{n}/Dup.kt"))).collect();
        for p in dup.iter().rev() {
            i.update(p, "package d\nclass Dup\n");
        }
        let v = i.find("Dup", true, 10, true, &|_| Near::default());
        assert_eq!(v.into_iter().map(|h| h.path).collect::<Vec<_>>(), dup);
        // the nearer first: main before test sources, a module's own before another's
        let sets = [("app/src/androidTest", "a"), ("app/src/main", "b"), ("app/src/test", "c")];
        for (p, m) in sets.into_iter().chain([("lib/src/test", "d")]) {
            let text = format!("package {m}\nclass Gadget\n");
            i.update(&Path::new("/p").join(p).join("kotlin/q/G.kt"), &text);
        }
        let module =
            |p: &Path| ["/p/app", "/p/lib"].iter().map(Path::new).find(|m| p.starts_with(m));
        let here = Path::new("/p/lib/src/main/kotlin/r/X.kt");
        let near = |p: &Path| super::near(p, Some(here), |_| false, module, |_, _| true);
        let v: Vec<_> = i.find("Gadget", true, 10, false, &near).into_iter().map(hit).collect();
        let packages: Vec<_> = v.iter().map(|x| &x[..1]).collect();
        // the editor's module first (its test sources), then main before test sources
        assert_eq!(packages, ["d", "b", "a", "c"], "{v:?}");
        // a qualified query: the nearer first too (the path the other way)
        i.update(Path::new("/p/app/src/main/kotlin/a/W.kt"), "package a.ui\nclass Widget\n");
        i.update(Path::new("/p/lib/src/main/kotlin/z/W.kt"), "package z.ui\nclass Widget\n");
        let v: Vec<_> = i.find("ui.Widget", true, 10, true, &near).into_iter().map(hit).collect();
        let want = ["z.ui /p/lib/src/main/kotlin/z/W.kt", "a.ui /p/app/src/main/kotlin/a/W.kt"];
        assert_eq!(v[..2], want, "{v:?}");
        // the qualified name as Java's `compareToIgnoreCase`: `ı` is `I`, before `z`
        let n = Near::default();
        let of = |a: Qualified<'static>, b: Qualified<'static>| move || ((n, a), (n, b));
        let less = std::cmp::Ordering::Less;
        let (i_w, z_w) = (["\u{131}", "", "Widget"], ["z", "", "Widget"]);
        assert_eq!(same_name_order("Widget", "Widget", of(i_w, z_w)), less);
        // names equal but for case: by the name itself (`QaA` before `Qaa`), before the package
        assert_eq!(same_name_order("QaA", "Qaa", of(["z", "", "QaA"], ["a", "", "Qaa"])), less);
        // the qualified name without case in ASCII too: `a.W` before `B.W`
        assert_eq!(same_name_order("W", "W", of(["a", "", "W"], ["B", "", "W"])), less);
        let (abxy, zoo) = (["c", "", "AbxyCardXy"], ["c", "", "ZooCardX"]);
        assert_eq!(same_name_order("AbxyCardXy", "`ZooCardX`", of(abxy, zoo)), less);
        assert_eq!(ignore_case("\u{df}", "ss"), std::cmp::Ordering::Greater);
        // ASCII: without case (`ab` before `B`), not by the bytes
        assert_eq!(ignore_case("ab", "B"), less);
        assert_eq!(ignore_case("\u{130}.Widget", "z.Widget"), less);
        // a package outside ASCII (nucleo's final sigma check, docs section 2): no panic
        i.update(Path::new("/p/s/A.kt"), "package ςσé\nclass σé\n");
        i.update(Path::new("/p/s/B.kt"), "package demo\nclass σé\n");
        assert_eq!(i.find("σé", true, 10, true, &|_| Near::default()).len(), 2);
        assert_eq!(i.search("σé", true, 10).len(), 2);
    }

    #[test]
    fn near_follows_android_studio_s_proximity_terms() {
        let module =
            |p: &Path| ["/p/app", "/p/lib"].iter().map(Path::new).find(|m| p.starts_with(m));
        let here = Path::new("/p/app/src/main/kotlin/q/Here.kt");
        // the build file of /p/app names Kotlin Multiplatform sets and a flavor's set
        let build = "kotlin { sourcesets { commonmain; commontest } } freedebugimplementation";
        let known = |_: &Path, set: &str| known_set(set, build);
        let at = |p: &str, open: bool| near(Path::new(p), Some(here), |_| open, module, known);
        let main = "/p/app/src/main/kotlin/q/A.kt";
        // opened in a tab, same folder, same source root
        assert_eq!(at(main, true)[0], 1);
        assert_eq!(at(main, false)[0], 0);
        assert_eq!((at(main, false)[1], at("/p/app/src/main/kotlin/r/A.kt", false)[1]), (1, 0));
        assert_eq!(at("/p/app/src/main/kotlin/r/A.kt", false)[2], 1);
        assert_eq!(at("/p/app/src/main/java/r/A.kt", false)[2], 0);
        // the module: the same 2, another of the project 1, none 0
        let modules = [main, "/p/lib/src/main/kotlin/A.kt", "/c/A.java"];
        assert_eq!(modules.map(|p| at(p, false)[3]), [2, 1, 0]);
        // main 3, test 2, resources 1, other 0
        let kinds = [
            "/p/app/src/test/kotlin/A.kt",
            "/p/app/src/androidTestDebug/java/A.kt",
            "/p/app/src/commonTest/kotlin/A.kt",
            "/p/app/src/main/resources/a.txt",
            "/p/app/build.gradle",
        ];
        assert_eq!(at(main, false)[4], 3);
        assert_eq!(kinds.map(|p| at(p, false)[4]), [2, 2, 2, 1, 0]);
        // a set Gradle does not register is no source root; a flavor in the build file is one
        assert_eq!(at("/p/app/src/unused/java/A.kt", false)[4], 0);
        assert_eq!(at("/p/app/src/freeDebug/java/A.kt", false)[4], 3);
        assert!(known_set("testFixtures", "") && !known_set("freeDebug", "debug"));
        assert!(!known_set("releaseDebug", "") && !known_set("mainDebug", ""));
        assert!(!known_set("testMain", "") && known_set("testFixturesRelease", ""));
        assert!(known_set("\u{39f}\u{3a3}", &lower("\u{39f}\u{3a3}Implementation")));
        // a folder `ος` (a final sigma) and `ΟΣ` in the build file
        assert!(known_set("\u{3bf}\u{3c2}", &lower("\u{39f}\u{3a3}Implementation")));
        // `debug` and `release` with no build file text
        assert!(known_set("debug", "") && known_set("release", ""));
        // `src` deeper in the module's folder is no source root
        assert_eq!(at("/p/app/docs/src/main/java/n.txt", false)[4], 0);
        // a set folder not under `src`, and `res` (not `java`, `kotlin` or `resources`): no root
        assert_eq!(at("/p/app/other/main/java/n.txt", false)[4], 0);
        assert_eq!(at("/p/app/src/main/res/n.txt", false)[4], 0);
        // the editor's file in no source root: no file shares its root
        let docs_h = Some(Path::new("/p/app/docs/H.kt"));
        let docs = |p: &str| near(Path::new(p), docs_h, |_| false, module, known);
        assert_eq!(docs("/p/app/a/n.txt")[2], 0);
        // `src` above the module's folder is no source root
        let deep = |p: &Path| Some(Path::new("/w/src/d/kotlin/app")).filter(|m| p.starts_with(m));
        let h = Path::new("/w/src/d/kotlin/app/src/main/kotlin/q/H.kt");
        let t = Path::new("/w/src/d/kotlin/app/src/test/kotlin/a/W.kt");
        let t = near(t, Some(h), |_| false, deep, known);
        assert_eq!((t[2], t[4]), (0, 2));
        // no file in the editor: no tab, root or kind; a library item in the same module (none)
        let none = |p: &str| near(Path::new(p), None, |_| true, module, known);
        assert_eq!(none(main), [0, 1, 0, 1, 0, 0, 1]);
        assert_eq!(none("/c/A.java"), [0, 1, 0, 2, 0, 0, 1]);
    }

    #[test]
    fn fuzzy_class_search_ranks_prefix_first() {
        let hits = index().search("UsRe", true, 10);
        assert_eq!(hits[0].name, "UserRepository");
        let hits = index().search("user", true, 10);
        assert_eq!(hits[0].name, "User");
        assert!(
            hits.iter().all(|h| h.name != "UserCard"),
            "funs are not types"
        );
    }

    #[test]
    fn definition_prefers_imported_declaration() {
        let defs = index().definitions("User", Path::new("/p/ui/Card.kt"));
        assert_eq!(defs[0].path, Path::new("/p/data/User.kt"));
        assert_eq!(defs.len(), 2);
    }

    #[test]
    fn hierarchy_implementations_and_overrides() {
        let mut i = Index::default();
        i.update(
            Path::new("/p/Api.kt"),
            "interface Api { fun load(): Int }\nabstract class Base : Api\n",
        );
        i.update(Path::new("/p/Impl.kt"), "class Impl : Base() { override fun load() = 1 }\nclass Other : Api {\n override fun load() = 2\n}\n");
        let names = |v: Vec<Hit>| v.into_iter().map(|h| h.name).collect::<Vec<_>>();
        let mut impls = names(i.implementations("Api"));
        impls.sort();
        assert_eq!(
            impls,
            vec!["Base", "Impl", "Other"],
            "direct and through Base"
        );
        assert_eq!(i.overridden("Impl", "load").unwrap().name, "Api.load");
        assert!(i.overridden("Api", "load").is_none());
        let mut m = names(i.member_implementations("Api", "load"));
        m.sort();
        assert_eq!(m, vec!["Impl.load", "Other.load"]);
        // the same, for every member at once
        assert_eq!(i.overridden_in("Impl")["load"].name, "Api.load");
        assert!(i.overridden_in("Api").is_empty());
        let mut all = names(i.member_implementations_in("Api").remove("load").unwrap());
        all.sort();
        assert_eq!(all, m);
        i.remove(Path::new("/p/Impl.kt"));
        assert_eq!(names(i.implementations("Api")), vec!["Base"]);
    }

    #[test]
    fn fun_interface_is_implemented_by_its_lambdas() {
        let mut i = Index::default();
        i.update(
            Path::new("/p/V.kt"),
            "internal fun interface ScreenValidator {\n    fun validate(s: Int): Int\n}\n\nfun validator(): ScreenValidator = ScreenValidator { s ->\n    s\n}\n",
        );
        i.update(
            Path::new("/p/Use.kt"),
            "fun run() {\n    load(ScreenValidator { it })\n    if (x) { }\n    ScreenValidator { }\n}\ninterface Plain\nval p = Plain { }\n",
        );
        let d = i.named("ScreenValidator").next().unwrap().2;
        assert_eq!(d.kind, Kind::Interface, "`fun interface` is a declaration");
        assert!(d.has_modifier("fun"));
        let mut impls: Vec<String> = i
            .implementations("ScreenValidator")
            .into_iter()
            .map(|h| h.name)
            .collect();
        impls.sort();
        assert_eq!(
            impls,
            [
                "ScreenValidator { } in run",
                "ScreenValidator { } in validator"
            ]
        );
        assert!(
            i.implementations("Plain").is_empty(),
            "only a `fun interface` has lambda implementations"
        );
    }

    #[test]
    fn name_map_follows_updates_and_removals() {
        let mut i = index();
        assert_eq!(i.named("User").count(), 2);
        i.update(
            Path::new("/p/other/User.kt"),
            "package com.other\nclass Person\n",
        );
        assert_eq!(i.named("User").count(), 1);
        assert_eq!(i.named("Person").count(), 1);
        i.remove_under(Path::new("/p/data"));
        assert_eq!(i.named("User").count(), 0);
        assert!(i.find_type("UserRepository").is_none());
        assert_eq!(i.members("Person").count(), 0);
    }

    #[test]
    fn completion_and_imports() {
        let i = index();
        let c = i.complete("UserC", 5);
        assert_eq!(c[0].name, "UserCard");
        assert!(c[0].detail.starts_with("@Composable fun(user: User)"));
        assert_eq!(
            i.import_for("UserRepository").as_deref(),
            Some("com.data.UserRepository")
        );
    }
}
