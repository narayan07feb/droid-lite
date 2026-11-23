//! The word index: for each code file, the identifier words it spells (comments and strings too:
//! more is safe), so Find usages reads only the files that can use a name instead of every file.
//! Words are interned to `u32` ids; each word keeps the sorted ids of the files that spell it.
//! Each file keeps its [`Stamp`] from when it was read, so a copy saved on disk is checked file by
//! file when the project opens again ([`save`], [`load`]).

use crate::project::Stamp;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A file's [`Stamp`] on disk, and whether it can be trusted to tell a later change: not when the
/// file was modified within [`RACY`] of now, as a same-size edit in the same tick of a coarse
/// clock (FAT, exFAT) would keep every time the same (like git's "racily clean").
pub fn disk_stamp(p: &Path) -> Option<(Stamp, bool)> {
    let now = now();
    let st = crate::project::stamp(&std::fs::metadata(p).ok()?);
    let trusted = trusted_stamp(&st, now, true);
    Some((st, trusted))
}

/// Whether `st` can tell a later change at `now`: its modification time is [`RACY`] old, and so
/// is its change time (`ctime`, which setting the modification time back does not set back),
/// when `check_ctime` and the platform has one.
fn trusted_stamp(st: &Stamp, now: SystemTime, check_ctime: bool) -> bool {
    let old = |t: SystemTime| t + RACY <= now;
    st.1.is_some_and(old) && (!check_ctime || ctime_of(st).is_some_and(old))
}

#[cfg(unix)]
fn ctime_of(st: &Stamp) -> Option<SystemTime> {
    let (secs, nanos) = (u64::try_from(st.2[1]).ok()?, u32::try_from(st.2[2]).ok()?);
    (nanos < 1_000_000_000)
        .then(|| UNIX_EPOCH.checked_add(Duration::new(secs, nanos)))
        .flatten()
}

#[cfg(not(unix))]
fn ctime_of(_: &Stamp) -> Option<SystemTime> {
    Some(UNIX_EPOCH)
}

/// The stamp, trust and text of `p`: stamped before the body is read (`between` runs in the
/// gap), and stamped again after it, so a file that changed while it was read is never trusted.
fn read_trusted(p: &Path, between: &dyn Fn()) -> Option<(Stamp, bool, String)> {
    let (st, trusted) = disk_stamp(p)?;
    between();
    let text = std::fs::read_to_string(p).ok()?;
    Some((st, trusted && unchanged_since(p, &st), text))
}

/// Whether `p` still has the stamp `st` (read before its body): a file that changed while it was
/// read is not trusted to be what its words say.
pub fn unchanged_since(p: &Path, st: &Stamp) -> bool {
    std::fs::metadata(p).is_ok_and(|m| crate::project::stamp(&m) == *st)
}

/// The coarsest file time a disk may keep (FAT's two seconds).
const RACY: Duration = Duration::from_secs(2);

/// The wall clock ([`TEST_NOW`] in tests that set it).
fn now() -> SystemTime {
    #[cfg(test)]
    {
        if let Some(t) = TEST_NOW.get() {
            return t;
        }
        // an hour on: the files a test writes (their change time is new) are old enough
        SystemTime::now() + Duration::from_secs(3600)
    }
    #[cfg(not(test))]
    SystemTime::now()
}

#[cfg(test)]
thread_local! {
    /// What [`now`] says on this thread.
    pub static TEST_NOW: std::cell::Cell<Option<SystemTime>> = const { std::cell::Cell::new(None) };
}

/// The number of a dictionary, new for each one made.
struct Epoch(u64);

impl Default for Epoch {
    fn default() -> Epoch {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Epoch(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// The words of each indexed file.
#[derive(Default)]
pub struct Words {
    ids: HashMap<Box<str>, u32>,
    /// Each word by id (for saving).
    names: Vec<Arc<str>>,
    /// How many files spell each word, by id (a word nobody spells goes at the next save). No
    /// list of the files: a search asks each file for its own words.
    refs: Vec<u32>,
    /// Each file by id; a removed file leaves `None` until its id is taken again.
    files: Vec<Option<FileWords>>,
    by_path: HashMap<PathBuf, u32>,
    free: Vec<u32>,
    /// Changes with each word added or dropped: ids looked up for one version stay good.
    version: u64,
    /// Which dictionary this is: no two ever have the same, so ids looked up in one are never
    /// taken for another's (a restored copy replaces the words with another dictionary).
    epoch: Epoch,
    /// Files put in so far (tests count them).
    #[cfg(test)]
    pub puts: usize,
}

#[derive(Clone)]
struct FileWords {
    path: Arc<Path>,
    /// Size and times when it was read; `None` for a text that was not read from disk.
    stamp: Option<Stamp>,
    /// The stamp can tell a later change (the file was not modified just before it was read).
    trusted: bool,
    words: Arc<[u32]>,
}

/// Each identifier word `text` spells, once (the same split as the worker's name filter).
pub fn words_of(text: &str) -> std::collections::HashSet<&str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| w.starts_with(|c: char| c.is_alphabetic() || c == '_'))
        .collect()
}

/// Whether `name` is one plain word the index can look up (a backticked name with a space is
/// not).
pub fn is_word(name: &str) -> bool {
    // (what [`words_of`] gives for it: the one word that is the whole name)
    name.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_alphanumeric() || c == '_')
}

impl Words {
    /// Puts `path` in with the words of `text` (replacing what it had).
    #[cfg(test)]
    pub fn set(&mut self, path: &Path, stamp: Option<Stamp>, trusted: bool, text: &str) {
        let words: Vec<&str> = words_of(text).into_iter().collect();
        self.set_words(path, stamp, trusted, &words);
    }

    /// Puts `path` in with its `words` ([`words_of`] its text, split before taking a lock).
    pub fn set_words(&mut self, path: &Path, stamp: Option<Stamp>, trusted: bool, words: &[&str]) {
        self.put_batch(&[(path, Some((stamp, trusted, words)))]);
    }

    /// Puts each file of `batch` in (replacing what it had) or takes it out, counting how many files
    /// spell each word. A path that comes more than once counts as its last.
    pub fn put_batch(&mut self, batch: &[Batched]) {
        let ids: Vec<IdBatched> = batch
            .iter()
            .map(|(path, put)| {
                let put = put.map(|(stamp, trusted, words)| {
                    let mut ids: Vec<u32> = words.iter().map(|w| self.intern(w)).collect();
                    ids.sort_unstable();
                    ids.dedup();
                    (stamp, trusted, ids.into_boxed_slice())
                });
                (*path, put)
            })
            .collect();
        self.put_ids(ids);
    }

    /// [`Words::put_batch`] with the words as sorted ids.
    fn put_ids(&mut self, batch: Vec<IdBatched>) {
        let last: HashMap<&Path, usize> = batch
            .iter()
            .enumerate()
            .map(|(k, (p, _))| (*p, k))
            .collect();
        for (path, _) in &batch {
            let Some(id) = self.by_path.remove(*path) else {
                continue;
            };
            if let Some(f) = self.files[id as usize].take() {
                for &w in f.words.iter() {
                    self.refs[w as usize] -= 1;
                }
            }
            self.free.push(id);
        }
        for (k, (path, put)) in batch.into_iter().enumerate() {
            let Some((stamp, trusted, words)) = put else {
                continue;
            };
            if last[path] != k {
                continue; // an earlier copy of a path that comes again
            }
            #[cfg(test)]
            {
                self.puts += 1;
            }
            let id = self.free.pop().unwrap_or(self.files.len() as u32);
            for &w in words.iter() {
                self.refs[w as usize] += 1;
            }
            let entry = FileWords {
                path: Arc::from(path),
                stamp,
                trusted,
                words: Arc::from(words),
            };
            match self.files.get_mut(id as usize) {
                Some(slot) => *slot = Some(entry),
                None => self.files.push(Some(entry)),
            }
            self.by_path.insert(path.to_path_buf(), id);
        }
    }

    /// How many words no file spells any more.
    #[cfg(test)]
    fn dead(&self) -> usize {
        self.refs.iter().filter(|&&r| r == 0).count()
    }

    /// Drops the words no file spells any more (their ids are given again from 0).
    #[cfg(test)]
    fn compact(&mut self) {
        let mut map = vec![u32::MAX; self.names.len()];
        let (mut names, mut refs) = (Vec::new(), Vec::new());
        for (old, (n, r)) in self.names.drain(..).zip(self.refs.drain(..)).enumerate() {
            if r > 0 {
                map[old] = names.len() as u32;
                names.push(n);
                refs.push(r);
            }
        }
        // the map keeps the order: a file's sorted ids stay sorted
        for f in self.files.iter_mut().flatten() {
            f.words = f.words.iter().map(|&w| map[w as usize]).collect();
        }
        self.ids = names
            .iter()
            .enumerate()
            .map(|(k, n)| (Box::from(&**n), k as u32))
            .collect();
        (self.names, self.refs) = (names, refs);
        self.version += 1;
    }

    /// The ids of `names` that some file spells (a name never seen is in no file). For
    /// [`Words::spells`]: the names must each be one plain word ([`is_word`]).
    pub fn ids_of(&self, names: &[String]) -> Vec<u32> {
        #[cfg(test)]
        ID_LOOKUPS.with(|n| n.set(n.get() + names.len()));
        let mut ids: Vec<u32> = names
            .iter()
            .filter_map(|n| self.ids.get(n.as_str()).copied())
            .collect();
        // sorted, so a file's sorted words are met by one pass ([`Words::spells`])
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// The dictionary's version: ids from [`Words::ids_of`] are good while it stays.
    pub fn version(&self) -> (u64, u64) {
        (self.epoch.0, self.version)
    }

    fn intern(&mut self, w: &str) -> u32 {
        if let Some(&id) = self.ids.get(w) {
            return id;
        }
        let id = self.names.len() as u32;
        self.names.push(Arc::from(w));
        self.refs.push(0);
        self.ids.insert(w.into(), id);
        self.version += 1;
        id
    }

    /// Takes `path` out.
    #[cfg(test)]
    pub fn remove(&mut self, path: &Path) {
        self.put_batch(&[(path, None)]);
    }

    /// The stamp `path` was read with and whether it can be trusted; `None` when not indexed.
    pub fn stamp(&self, path: &Path) -> Option<(Option<&Stamp>, bool)> {
        let f = self.files[*self.by_path.get(path)? as usize].as_ref()?;
        Some((f.stamp.as_ref(), f.trusted))
    }

    /// Whether `path` spells one of the words `ids` ([`Words::ids_of`]), when the index can
    /// tell: it holds the file, read at `now` (its stamp on disk now) with a stamp that tells a
    /// later change. `None`: the file must be read.
    pub fn spells(&self, path: &Path, now: &Stamp, ids: &[u32]) -> Option<bool> {
        let f = self.files[*self.by_path.get(path)? as usize].as_ref()?;
        if !f.trusted || f.stamp.as_ref() != Some(now) {
            return None;
        }
        Some(shares(&f.words, ids))
    }

    /// Where the trusted words of `path` are kept (tests tell a file read again by it).
    #[cfg(test)]
    pub fn kept(&self, path: &Path) -> Option<usize> {
        let f = self.files[*self.by_path.get(path)? as usize].as_ref()?;
        f.trusted.then_some(f.words.as_ptr() as usize)
    }

    /// The indexed files that spell `word`.
    #[cfg(test)]
    pub fn files_with(&self, word: &str) -> impl Iterator<Item = &Path> {
        let id = self.ids.get(word).copied();
        self.files
            .iter()
            .flatten()
            .filter(move |f| id.is_some_and(|id| f.words.binary_search(&id).is_ok()))
            .map(|f| &*f.path)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.by_path.len()
    }

    /// About how many bytes the index holds on the heap (the budget test prints it).
    #[cfg(test)]
    pub fn heap_bytes(&self) -> usize {
        use std::mem::size_of;
        let words: usize = self.names.iter().map(|n| n.len()).sum();
        let refs = self.refs.capacity() * 4;
        let files: usize = self
            .files
            .iter()
            .flatten()
            .map(|f| f.words.len() * 4 + f.path.as_os_str().len() * 2)
            .sum();
        // the words twice (by id and in the map), map slots, posting and file headers
        words * 2
            + refs
            + files
            + self.ids.capacity() * (size_of::<Box<str>>() + 8)
            + self.files.capacity() * size_of::<Option<FileWords>>()
            + self.by_path.capacity() * (size_of::<PathBuf>() + 8)
    }
}

// ---------------------------------------------------------------- the project's word index

/// How far the word index of the open project is.
#[derive(Clone, Debug, PartialEq)]
pub enum Progress {
    /// No project, or none asked for yet.
    Idle,
    /// Reading the saved copy.
    Loading,
    /// Reading the files the saved copy did not have (or had older).
    Reading {
        done: usize,
        total: usize,
    },
    /// Waits while mac-guard says memory is critical.
    Paused {
        done: usize,
        total: usize,
    },
    Ready,
}

enum Msg {
    /// `project`: the count [`WordIndex::open`] gave it, so an older open still queued is dropped.
    Open {
        root: PathBuf,
        files: Vec<PathBuf>,
        project: u64,
    },
    Changed(Vec<PathBuf>),
    /// Paths that are gone (files or folders): each file at or under one is taken out.
    Under(Vec<PathBuf>),
    /// Files that are gone: each is taken out by its path, no walk of the index.
    GoneFiles(Vec<PathBuf>),
    /// Answered when every message before it is applied (tests wait on it).
    #[cfg(test)]
    Barrier(Sender<()>),
    Close,
}

/// The word index of the open project, built and kept up to date by its own thread: files are
/// read in chunks; a saved copy for the project (and its commit) is read first and only files
/// whose stamp moved are read again; changed files come through [`WordIndex::changed`]. Until a
/// file is in, a search reads it ([`Words::spells`] says `None`), so a search is never wrong,
/// only slower. While mac-guard says memory is critical, reading waits.
pub struct WordIndex {
    shared: Arc<Shared>,
    tx: Mutex<Option<Sender<Msg>>>,
    /// Says whether memory is critical now (mac-guard's status; tests set their own).
    critical: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Where saved copies go; `None` saves nothing.
    dir: Option<PathBuf>,
    /// How long without a change before one is saved ([`SAVE_AFTER`]; tests shorten it).
    save_after: Duration,
    /// Runs between a file's stat and its read in the index thread (tests change the file there).
    gap: Arc<dyn Fn() + Send + Sync>,
}

/// What the window, the searches and the index thread share. The words have their own lock;
/// how far the index is and which project it is for are read without it, so a search or the
/// status line never waits for a chunk or a save.
#[derive(Default)]
struct Shared {
    inner: Mutex<Inner>,
    progress: Mutex<Option<Progress>>,
    /// Counts opened projects: words read for an older one are dropped.
    project: AtomicU64,
    /// Saved copies the index thread tried to read (tests count them).
    #[cfg(test)]
    restores: AtomicU64,
    /// The most files put in at once (tests bound it).
    #[cfg(test)]
    max_batch: AtomicU64,
    /// Removals that walked the whole index (tests bound them).
    #[cfg(test)]
    full_walks: AtomicU64,
    /// Saves put off because memory was critical (tests wait for them).
    #[cfg(test)]
    deferred: AtomicU64,
    /// Entries of the queue of files to read looked at by walks of it (tests bound them).
    #[cfg(test)]
    queue_scanned: AtomicU64,
}

#[derive(Default)]
pub struct Inner {
    words: Words,
    /// Files read from disk so far (tests count them).
    #[cfg(test)]
    pub read: usize,
}

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};

/// A file read from disk: its stamp, whether that tells a later change, and its text (`None`:
/// it is gone or not text).
type ReadFile = (PathBuf, Option<(Stamp, bool, String)>);

/// Files read per chunk; the lock is held only to put them in.
const CHUNK: usize = 64;
/// How often memory is checked while reading.
const MEMORY_CHECK: Duration = Duration::from_secs(2);
/// How long the index waits after a change before it saves its copy again.
const SAVE_AFTER: Duration = Duration::from_secs(30);
/// Saved copies kept per project (the newest commits).
const KEEP: usize = 3;
/// The most all saved copies may take on disk; the oldest go first.
const CAP: u64 = 200 << 20;

/// The longest the index thread held the words' lock, in microseconds (a chunk or a save;
/// measured by the budget test).
#[cfg(test)]
pub static LONGEST_HOLD: AtomicU64 = AtomicU64::new(0);

impl Default for WordIndex {
    fn default() -> Self {
        WordIndex::new(cache_dir(), Arc::new(memory_critical))
    }
}

/// Whether mac-guard says memory is critical now.
fn memory_critical() -> bool {
    crate::preview::room().contains("memory is critical")
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Starts another project (or none): its number, with `p` as its progress. Under the
    /// progress lock, so a late progress of the older one cannot land after it.
    fn begin(&self, p: Option<Progress>) -> u64 {
        let mut g = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        let project = self.project.fetch_add(1, Ordering::SeqCst) + 1;
        *g = p;
        project
    }
    /// Shows `p` when `project` is still the one open.
    fn set_progress_if(&self, project: u64, p: Progress) {
        let mut g = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        if self.is(project) {
            *g = Some(p);
        }
    }
    fn is(&self, project: u64) -> bool {
        self.project.load(Ordering::SeqCst) == project
    }
}

impl WordIndex {
    pub fn new(dir: Option<PathBuf>, critical: Arc<dyn Fn() -> bool + Send + Sync>) -> WordIndex {
        WordIndex {
            shared: Arc::default(),
            tx: Mutex::new(None),
            critical,
            dir,
            save_after: SAVE_AFTER,
            gap: Arc::new(|| {}),
        }
    }

    /// Runs `gap` in the index thread between a file's stat and its read (tests).
    #[cfg(test)]
    pub fn with_gap(mut self, gap: Arc<dyn Fn() + Send + Sync>) -> WordIndex {
        self.gap = gap;
        self
    }

    /// Saves after `after` without a change (tests).
    #[cfg(test)]
    pub fn with_save_after(mut self, after: Duration) -> WordIndex {
        self.save_after = after;
        self
    }

    fn send(&self, m: Msg) {
        let mut tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        if tx.is_none() {
            let (t, rx) = channel();
            let (shared, critical, dir, save_after, gap) = (
                self.shared.clone(),
                self.critical.clone(),
                self.dir.clone(),
                self.save_after,
                self.gap.clone(),
            );
            let spawned = std::thread::Builder::new()
                .name("droid-lite-words".into())
                .spawn(move || {
                    below_the_editor();
                    run(rx, shared, critical, dir, save_after, gap)
                });
            if spawned.is_err() {
                eprintln!("droid-lite: could not start the word index; searches read every file");
                // no thread will ever finish `Loading`
                *self.shared.progress.lock().unwrap_or_else(|e| e.into_inner()) = None;
                return;
            }
            *tx = Some(t);
        }
        if let Some(t) = tx.as_ref() {
            let _ = t.send(m);
        }
    }

    /// Starts the index of the project at `root` with its code files (the old one is dropped).
    pub fn open(&self, root: &Path, files: Vec<PathBuf>) {
        // the index thread swaps the words (the window never waits for its lock)
        let project = self.shared.begin(Some(Progress::Loading));
        self.send(Msg::Open {
            root: root.to_path_buf(),
            files,
            project,
        });
    }

    /// Files known to be gone: each leaves the index by its path (no walk of the index), and the
    /// copy saved next.
    pub fn gone_files(&self, paths: Vec<PathBuf>) {
        if !paths.is_empty() && self.progress() != Progress::Idle {
            self.send(Msg::GoneFiles(paths));
        }
    }

    /// Paths that are gone and not known to be files (the watcher may name only a deleted
    /// folder, even one called `x.kt`): the files at or under them leave the index.
    pub fn gone_under(&self, dirs: Vec<PathBuf>) {
        if !dirs.is_empty() && self.progress() != Progress::Idle {
            self.send(Msg::Under(dirs));
        }
    }

    /// How many removals walked the whole index (tests).
    #[cfg(test)]
    pub fn full_walks(&self) -> u64 {
        self.shared.full_walks.load(Ordering::SeqCst)
    }

    /// Puts `words` in place of the index's, giving back what was there (tests swap in another
    /// dictionary).
    #[cfg(test)]
    pub fn swap_words(&self, words: Words) -> Words {
        std::mem::replace(&mut self.shared.lock().words, words)
    }

    /// Returns when the index thread has applied every message sent before (tests).
    #[cfg(test)]
    pub fn barrier(&self) {
        let (tx, rx) = channel();
        self.send(Msg::Barrier(tx));
        rx.recv_timeout(Duration::from_secs(30)).expect("the index thread answers");
    }

    /// Drops the index (another project opens, or none).
    pub fn close(&self) {
        self.shared.begin(None);
        if self.tx.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            self.send(Msg::Close); // the index thread drops the words
        } else if let Some(mut i) = self.try_lock() {
            // no thread: only a search's few files are in
            let old = std::mem::take(&mut i.words);
            drop(i);
            drop(old);
        }
    }

    /// Code files that changed on disk (a save, another editor, a branch checkout): read again.
    pub fn changed(&self, paths: Vec<PathBuf>) {
        if !paths.is_empty() && self.progress() != Progress::Idle {
            self.send(Msg::Changed(paths));
        }
    }

    #[cfg(test)]
    pub fn lock(&self) -> MutexGuard<'_, Inner> {
        self.shared.lock()
    }

    /// The words, unless the index thread holds them now (a chunk or a save): a search then
    /// reads the files instead of waiting.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, Inner>> {
        match self.shared.inner.try_lock() {
            Ok(g) => Some(g),
            Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// Which opened project the words are for ([`WordIndex::open`] counts them).
    pub fn project(&self) -> u64 {
        self.shared.project.load(Ordering::SeqCst)
    }

    pub fn progress(&self) -> Progress {
        let p = self
            .shared
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        p.clone().unwrap_or(Progress::Idle)
    }

    /// What a search should say while the index is not ready (`None` when it is, or no project).
    pub fn status(&self) -> Option<String> {
        match self.progress() {
            Progress::Idle | Progress::Ready => None,
            Progress::Loading => Some("word index loading: files it lacks are read".into()),
            Progress::Reading { done, total } => Some(format!(
                "word index at {done} of {total} files: the others are read"
            )),
            Progress::Paused { done, total } => Some(format!(
                "word index paused at {done} of {total} files (memory is critical): the others are read"
            )),
        }
    }
}

impl Inner {
    pub fn words(&mut self) -> &mut Words {
        &mut self.words
    }
}

/// Puts the thread below the editor's, like the code insight worker.
fn below_the_editor() {
    #[cfg(target_os = "macos")]
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
}

/// Notes how long the words' lock was held since `t`.
fn held(t: Instant) {
    #[cfg(test)]
    LONGEST_HOLD.fetch_max(t.elapsed().as_micros() as u64, Ordering::Relaxed);
    let _ = t;
}

/// The files still to read: taken from the back, in the order they were queued. A path that
/// is waiting already stays where it is (it is read as it is on disk when its turn comes), so
/// a report of it is one hash lookup. `queued` holds each waiting path with the number of its
/// entry in `todo`: an entry whose number is not there was cancelled ([`Queue::cancel`]) and is
/// passed over when its turn comes.
#[derive(Default)]
struct Queue {
    todo: std::collections::VecDeque<(u64, PathBuf)>,
    queued: HashMap<PathBuf, u64>,
    /// The number the next entry gets.
    next: u64,
    /// Entries looked at by walks of the whole queue (tests bound it).
    scanned: u64,
}

impl Queue {
    /// `files` in the order they are to be read.
    fn new(files: Vec<PathBuf>) -> Queue {
        let mut q = Queue::default();
        for p in files {
            q.push_front(p);
        }
        q
    }

    /// Puts `p` in to be read after the ones waiting, unless it waits already.
    fn push_front(&mut self, p: PathBuf) {
        if let std::collections::hash_map::Entry::Vacant(e) = self.queued.entry(p.clone()) {
            e.insert(self.next);
            self.todo.push_front((self.next, p));
            self.next += 1;
        }
    }

    fn len(&self) -> usize {
        self.queued.len()
    }

    fn is_empty(&self) -> bool {
        self.queued.is_empty()
    }

    fn clear(&mut self) {
        self.todo.clear();
        self.queued.clear();
    }

    /// Reports of changed files: the ones not waiting go after those that are.
    fn report(&mut self, mut paths: Vec<PathBuf>) {
        paths.sort();
        paths.dedup();
        for p in paths.into_iter().rev() {
            self.push_front(p);
        }
    }

    /// Takes up to `n` files, the next to read first.
    fn take(&mut self, n: usize) -> Vec<PathBuf> {
        let mut chunk = Vec::new();
        while chunk.len() < n
            && let Some((k, p)) = self.todo.pop_back()
        {
            if self.queued.get(&p) == Some(&k) {
                self.queued.remove(&p);
                chunk.push(p);
            }
        }
        chunk
    }

    /// Drops the files `gone` says are gone (a walk of the whole queue).
    fn remove_where(&mut self, gone: impl Fn(&PathBuf) -> bool) {
        self.scanned += self.todo.len() as u64;
        self.todo.retain(|(_, p)| !gone(p));
        self.queued.retain(|p, _| !gone(p));
    }

    /// Drops the exact `paths` (one hash removal each; their entries are passed over later).
    fn cancel<'a>(&mut self, paths: impl IntoIterator<Item = &'a PathBuf>) {
        for p in paths {
            self.queued.remove(p);
        }
        // past twice the waiting files, the cancelled entries are cleared out in one walk
        if self.todo.len() > 2 * self.queued.len() + 64 {
            self.scanned += self.todo.len() as u64;
            let queued = &self.queued;
            self.todo.retain(|(k, p)| queued.get(p) == Some(k));
        }
    }
}

/// The word index thread: one project at a time; a newer message wins over the work at hand.
fn run(
    rx: Receiver<Msg>,
    shared: Arc<Shared>,
    critical: Arc<dyn Fn() -> bool + Send + Sync>,
    dir: Option<PathBuf>,
    save_after: Duration,
    gap: Arc<dyn Fn() + Send + Sync>,
) {
    let mut next: Option<Msg> = None;
    let mut root: Option<PathBuf> = None;
    let mut queue = Queue::default();
    // the project whose saved copy was not read because memory was critical at its open, and
    // what was reported meanwhile: the copy is read once memory is not critical
    // (the project's files as they are now: reports and deletions are applied to them in order)
    let mut retry: Option<(PathBuf, std::collections::BTreeSet<PathBuf>)> = None;
    let mut reported: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut total = 0;
    let mut project = 0;
    let mut dirty = false;
    // the first reading of the project (changes later do not make it "not ready")
    let mut building = false;
    let mut checked = Instant::now() - MEMORY_CHECK;
    loop {
        let msg = match next.take() {
            Some(m) => Some(m),
            None if !queue.is_empty() => rx.try_recv().ok(),
            None if dirty => match rx.recv_timeout(save_after) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => {
                    // no copy is made while memory is critical: it stays to do, and is tried
                    // again after the next quiet moment
                    if critical() {
                        #[cfg(test)]
                        shared.deferred.fetch_add(1, Ordering::SeqCst);
                        continue;
                    }
                    if let Some(r) = &root {
                        save_copy(dir.as_deref(), r, &shared, project);
                    }
                    dirty = false;
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            },
            None => match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => return,
            },
        };
        match msg {
            Some(Msg::Open {
                root: r,
                files,
                project: p,
            }) => {
                project = p;
                if !shared.is(project) {
                    continue; // a newer project is on its way
                }
                // no copy is decoded while memory is critical: the files are read when it is not
                let crit = critical();
                // this answer is the first chunk's: a critical one is asked again, and the
                // reading waits until that says it is not (an older poll never counts)
                checked = if crit { Instant::now() - MEMORY_CHECK } else { Instant::now() };
                retry = (crit && dir.is_some()).then(|| (r.clone(), files.iter().cloned().collect()));
                reported.clear();
                let kept = if crit {
                    None
                } else {
                    #[cfg(test)]
                    shared.restores.fetch_add(1, Ordering::SeqCst);
                    dir.as_deref().and_then(|d| load_copy(d, &r, &files))
                };
                let (words, left, trimmed) =
                    kept.unwrap_or_else(|| (Words::default(), files, false));
                let mut i = shared.lock();
                if !shared.is(project) {
                    continue;
                }
                let old = std::mem::replace(&mut i.words, words);
                drop(i);
                drop(old);
                total = left.len();
                building = total > 0;
                shared.set_progress_if(
                    project,
                    if building {
                        Progress::Reading { done: 0, total }
                    } else {
                        Progress::Ready
                    },
                );
                queue = Queue::new(left);
                root = Some(r);
                // a saved copy that lost files is written again, or the next open decodes them again
                dirty = trimmed;
                continue;
            }
            Some(Msg::Changed(paths)) => {
                if root.is_some() {
                    if let Some((_, files)) = retry.as_mut() {
                        files.extend(paths.iter().cloned());
                        reported.extend(paths.iter().cloned());
                    }
                    queue.report(paths);
                    if building {
                        total = total.max(queue.len());
                    }
                }
                continue;
            }
            Some(Msg::Under(dirs)) => {
                #[cfg(test)]
                shared.full_walks.fetch_add(1, Ordering::SeqCst);
                if root.is_some() {
                    let dirs: std::collections::HashSet<PathBuf> = dirs.into_iter().collect();
                    let under = |p: &PathBuf| p.ancestors().any(|a| dirs.contains(a));
                    queue.remove_where(under);
                    if let Some((_, files)) = retry.as_mut() {
                        files.retain(|p| !under(p));
                        reported.retain(|p| !under(p));
                    }
                    let mut i = shared.lock();
                    let gone: Vec<PathBuf> = i
                        .words
                        .by_path
                        .keys()
                        .filter(|p| under(p))
                        .cloned()
                        .collect();
                    if !gone.is_empty() {
                        let batch: Vec<Batched> = gone.iter().map(|p| (p.as_path(), None)).collect();
                        i.words.put_batch(&batch);
                        dirty = true;
                    }
                    drop(i);
                    // the folder was the last of what waited: the reading is done
                    if building && queue.is_empty() {
                        building = false;
                        total = 0;
                        dirty = true;
                        shared.set_progress_if(project, Progress::Ready);
                    }
                }
                continue;
            }
            Some(Msg::GoneFiles(paths)) => {
                if root.is_some() {
                    // a file that waits to be read, or to be restored, is not read: gone is gone
                    // (a report of it made again after this comes after)
                    queue.cancel(&paths);
                    #[cfg(test)]
                    shared.queue_scanned.store(queue.scanned, Ordering::SeqCst);
                    if let Some((_, files)) = retry.as_mut() {
                        for p in &paths {
                            files.remove(p);
                            reported.remove(p);
                        }
                    }
                    let batch: Vec<Batched> = paths.iter().map(|p| (p.as_path(), None)).collect();
                    shared.lock().words.put_batch(&batch);
                    dirty = true;
                    if building && queue.is_empty() {
                        building = false;
                        total = 0;
                        shared.set_progress_if(project, Progress::Ready);
                    }
                }
                continue;
            }
            #[cfg(test)]
            Some(Msg::Barrier(done)) => {
                let _ = done.send(());
                continue;
            }
            Some(Msg::Close) => {
                let old = std::mem::take(&mut shared.lock().words);
                drop(old);
                queue.clear();
                retry = None;
                root = None;
                dirty = false;
                building = false;
                continue;
            }
            None => {}
        }
        if queue.is_empty() {
            continue;
        }
        // memory: wait while it is critical, answering messages meanwhile
        if checked.elapsed() >= MEMORY_CHECK {
            checked = Instant::now();
            if critical() {
                let done = total - queue.len().min(total);
                if building {
                    shared.set_progress_if(project, Progress::Paused { done, total });
                }
                match rx.recv_timeout(MEMORY_CHECK) {
                    Ok(m) => next = Some(m),
                    Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                checked = Instant::now() - MEMORY_CHECK;
                continue;
            }
        }
        // memory is not critical now: the saved copy skipped at the open is read after all
        if let Some((r, files)) = retry.take()
            && let Some((words, left, trimmed)) = {
                #[cfg(test)]
                shared.restores.fetch_add(1, Ordering::SeqCst);
                let files: Vec<PathBuf> = files.into_iter().collect();
                dir.as_deref().and_then(|d| load_copy(d, &r, &files))
            }
        {
            let mut i = shared.lock();
            if !shared.is(project) {
                continue;
            }
            let old = std::mem::replace(&mut i.words, words);
            drop(i);
            drop(old);
            queue = Queue::new(left);
            queue.report(reported.drain().collect());
            total = queue.len();
            building = total > 0;
            shared.set_progress_if(
                project,
                if building {
                    Progress::Reading { done: 0, total }
                } else {
                    Progress::Ready
                },
            );
            dirty = trimmed;
            continue;
        }
        // a chunk: read and split into words without the lock, put in under it in one batch
        let read: Vec<ReadFile> = queue
            .take(CHUNK)
            .into_iter()
            .map(|p| {
                let got = read_trusted(&p, &*gap);
                (p, got)
            })
            .collect();
        let split: Vec<Option<Vec<&str>>> = read
            .iter()
            .map(|(_, got)| {
                got.as_ref()
                    .map(|(_, _, text)| words_of(text).into_iter().collect())
            })
            .collect();
        let batch: Vec<Batched> = read
            .iter()
            .zip(&split)
            .map(|((p, got), words)| {
                let put = match (got, words) {
                    (Some((st, trusted, _)), Some(w)) => Some((Some(*st), *trusted, w.as_slice())),
                    _ => None,
                };
                (p.as_path(), put)
            })
            .collect();
        let mut i = shared.lock();
        if !shared.is(project) {
            queue.clear();
            continue;
        }
        let t = Instant::now();
        #[cfg(test)]
        {
            i.read += batch.len();
            shared.max_batch.fetch_max(batch.len() as u64, Ordering::SeqCst);
        }
        i.words.put_batch(&batch);
        held(t);
        drop(i);
        if building && !queue.is_empty() {
            let done = total - queue.len();
            shared.set_progress_if(project, Progress::Reading { done, total });
        }
        dirty = true;
        if queue.is_empty() && building {
            building = false;
            total = 0;
            // (under critical memory the copy waits, as a later one does)
            if critical() {
                #[cfg(test)]
                shared.deferred.fetch_add(1, Ordering::SeqCst);
                dirty = true;
            } else {
                if let Some(r) = &root {
                    save_copy(dir.as_deref(), r, &shared, project);
                }
                dirty = false;
            }
            shared.set_progress_if(project, Progress::Ready);
        }
    }
}

/// [`Batched`] with the words as sorted ids.
type IdBatched<'a> = (&'a Path, Option<(Option<Stamp>, bool, Box<[u32]>)>);

/// One file of a batch: its path and, when it is to be put in (`None`: taken out), its stamp,
/// whether that tells a later change, and its words.
pub type Batched<'a> = (&'a Path, Option<(Option<Stamp>, bool, &'a [&'a str])>);

/// The saved copy for `root` (its commit's, else the newest), with the files of `files` whose
/// stamp on disk is the saved one; the rest are returned to be read. Files that are no longer
/// in the project are dropped.
fn load_copy(dir: &Path, root: &Path, files: &[PathBuf]) -> Option<(Words, Vec<PathBuf>, bool)> {
    let head = crate::git::head_sha(root).unwrap_or_default();
    let exact = cache_file(dir, root, &head);
    let others = saved_of(dir, root).into_iter().filter(|f| *f != exact);
    let (used, (_, _, mut words)) = std::iter::once(exact.clone())
        .chain(others)
        .filter_map(|f| Some((f.clone(), load_for(&f, root)?)))
        .next()?;
    // used now: pruning by age counts from the last use (a clean reopen writes no new copy)
    if let Ok(f) = std::fs::File::options().write(true).open(&used) {
        let _ = f.set_modified(SystemTime::now());
    }
    let want: std::collections::HashSet<&Path> = files.iter().map(PathBuf::as_path).collect();
    let gone: Vec<PathBuf> = words
        .by_path
        .keys()
        .filter(|p| !want.contains(p.as_path()))
        .cloned()
        .collect();
    let trimmed = !gone.is_empty();
    let gone: Vec<Batched> = gone.iter().map(|p| (p.as_path(), None)).collect();
    words.put_batch(&gone);
    let mut left = Vec::new();
    for p in files {
        let now = disk_stamp(p);
        let same = match (words.stamp(p), &now) {
            (Some((Some(was), true)), Some((st, _))) => was == st,
            _ => false,
        };
        if !same {
            left.push(p.clone());
        }
    }
    Some((words, left, trimmed))
}

/// Saves the index of `root` as its commit's copy (older copies past [`KEEP`] go). Under the
/// lock only the copy into memory is made (with the words no file spells any more dropped
/// first when they are many); the disk is written after it is let go.
fn save_copy(dir: Option<&Path>, root: &Path, shared: &Shared, project: u64) {
    save_copy_within(dir, root, shared, project, MAX_COPY, DECODED_BUDGET);
}

/// [`save_copy`] writing no copy of more than `max` bytes: it would be removed again (and
/// every older copy with it), and [`load`] reads no more than that.
fn save_copy_within(
    dir: Option<&Path>,
    root: &Path,
    shared: &Shared,
    project: u64,
    max: u64,
    budget: u64,
) {
    let Some(dir) = dir else { return };
    let head = crate::git::head_sha(root).unwrap_or_default();
    let file = cache_file(dir, root, &head);
    // under the lock only the shared words are copied; the size, the encoding and its checksum
    // are worked out after it is let go
    let snap = {
        let i = shared.lock();
        if !shared.is(project) {
            return;
        }
        let t = Instant::now();
        let snap = i.words.snapshot();
        held(t);
        snap
    };
    // the dead words of the copy go out of it, here and not under the lock
    let mut snap = snap;
    if snap.dead() * 4 > snap.names.len() {
        snap.compact();
    }
    let size = snap.encoded_len(root, &head);
    if size as u64 > max {
        eprintln!("droid-lite: the word index is too big to save ({size} bytes)");
        return;
    }
    // a copy the loader would refuse is no copy: the one there stays, and nothing is pruned
    let cost = snap.decoded_cost(root, &head, size);
    if cost > budget {
        eprintln!("droid-lite: the word index would take too much memory to read back ({cost} bytes)");
        return;
    }
    let bytes = snap.encode_sized(root, &head, size);
    if let Err(e) = write_file(&file, &bytes) {
        eprintln!("droid-lite: the word index was not saved: {e}");
        return;
    }
    for old in saved_of(dir, root).into_iter().skip(KEEP) {
        let _ = std::fs::remove_file(old);
    }
    prune(dir, SystemTime::now(), CAP);
}

/// How long a saved copy of a project not opened since is kept.
const STALE: Duration = Duration::from_secs(30 * 24 * 3600);

/// What a file in the cache folder is: one of our finished copies (`true`), one of our temp files
/// (`false`), or none of ours (`None`): our names are [`cache_file`]'s (16 hex digits, `-`, the
/// commit in hex) with `.words`, or `.tmp` and a process id for a copy being written.
fn cache_kind(name: &str) -> Option<bool> {
    let (stem, ext) = name.rsplit_once('.')?;
    let (key, head) = stem.split_once('-')?;
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
    if key.len() != 16 || !hex(key) || head.len() > 64 || !hex(head) {
        return None;
    }
    match ext {
        "words" => Some(true),
        _ => {
            let pid = ext.strip_prefix("tmp")?;
            (!pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit())).then_some(false)
        }
    }
}

/// Removes copies (of any project) not written for [`STALE`], copies left half written by a
/// crash (`.tmp…` older than a day), and the oldest copies past `cap` bytes in all. Only regular
/// files named like ours are touched: anything else in the folder stays.
fn prune(dir: &Path, now: SystemTime, cap: u64) {
    let mut kept: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(finished) = cache_kind(&name) else { continue };
        let Ok(meta) = e.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let time = meta.modified().ok();
        let age = time.and_then(|t| now.duration_since(t).ok());
        let old = if finished {
            age.is_some_and(|a| a > STALE)
        } else {
            age.is_some_and(|a| a > Duration::from_secs(24 * 3600))
        };
        if old {
            let _ = std::fs::remove_file(e.path());
        } else if finished {
            kept.push((time.unwrap_or(UNIX_EPOCH), meta.len(), e.path()));
        }
    }
    kept.sort_by_key(|k| std::cmp::Reverse(k.0));
    let mut total = 0;
    for (_, size, p) in kept {
        // a copy past the cap alone is none of ours: it goes, and costs the others nothing
        if size > cap {
            let _ = std::fs::remove_file(p);
            continue;
        }
        total += size;
        if total > cap {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The format of a saved index; another one is not read.
const FORMAT: u32 = 2;
const MAGIC: &[u8; 8] = b"DLWORDS\0";

/// Where saved indexes live: `DROID_LITE_CACHE_DIR/words`, else `~/Library/Caches/droid-lite/words`
/// (none in tests that did not set the folder).
pub fn cache_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("DROID_LITE_CACHE_DIR") {
        return Some(PathBuf::from(d).join("words"));
    }
    if cfg!(test) {
        return None;
    }
    let home = PathBuf::from(std::env::var_os("HOME")?);
    Some(home.join("Library/Caches/droid-lite/words"))
}

/// The start of the cache file names of the project at `root` (`DefaultHasher` may change with
/// the Rust version: then a project's old copies are not found, read again and pruned later).
pub fn project_key(root: &Path) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    root.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// The cache file of `root` at commit `head`.
pub fn cache_file(dir: &Path, root: &Path, head: &str) -> PathBuf {
    dir.join(format!("{}-{head}.words", project_key(root)))
}

/// Saves `words` of `root` at `head` to `file` (written aside, then moved over).
#[cfg(test)]
pub fn save(file: &Path, root: &Path, head: &str, words: &mut Words) -> std::io::Result<()> {
    words.compact();
    write_file(file, &words.snapshot().encode(root, head))
}

#[cfg(test)]
thread_local! {
    /// Runs when a snapshot is compacted (tests look at the words' lock there).
    static IN_COMPACT: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// Walks of a snapshot to work out its encoded size (tests bound them).
    static SIZE_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    /// Names looked up in the dictionary by [`Words::ids_of`] (tests bound them).
    pub static ID_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Steps of the comparisons in [`shares`] (tests bound them).
    pub static SHARE_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether the sorted `words` of a file and the sorted `ids` have one in common: a few ids are
/// searched for one by one, many are met in one pass over both.
fn shares(words: &[u32], ids: &[u32]) -> bool {
    if ids.len() <= 4 {
        #[cfg(test)]
        SHARE_STEPS.with(|n| {
            n.set(n.get() + ids.len() * (usize::BITS - words.len().leading_zeros()) as usize)
        });
        return ids.iter().any(|id| words.binary_search(id).is_ok());
    }
    let (mut a, mut b) = (0, 0);
    while a < words.len() && b < ids.len() {
        #[cfg(test)]
        SHARE_STEPS.with(|n| n.set(n.get() + 1));
        match words[a].cmp(&ids[b]) {
            std::cmp::Ordering::Less => a += 1,
            std::cmp::Ordering::Greater => b += 1,
            std::cmp::Ordering::Equal => return true,
        }
    }
    false
}

/// The words of an index copied for saving: only what is shared (the lock is let go before the
/// size is worked out or anything is encoded).
struct Snapshot {
    names: Vec<Arc<str>>,
    /// How many files spell each word (as in [`Words`]).
    refs: Vec<u32>,
    files: Vec<FileWords>,
}

impl Words {
    /// A copy of the words to save: reference counts, no word or path is copied.
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            names: self.names.clone(),
            refs: self.refs.clone(),
            files: self.files.iter().flatten().cloned().collect(),
        }
    }
}

impl Snapshot {
    /// The memory the loader charges for this copy (`bytes` of it encoded): the same estimator,
    /// so a copy over the budget is not written.
    fn decoded_cost(&self, root: &Path, head: &str, bytes: usize) -> u64 {
        let mut cost = bytes as u64 + (root.to_string_lossy().len() + head.len()) as u64;
        cost += self.names.iter().map(|w| word_cost(w.len())).sum::<u64>();
        for f in &self.files {
            cost += path_cost(f.path.to_string_lossy().len()) + ids_cost(f.words.len());
        }
        cost
    }

    /// Drops the words no file spells (their ids are given again from 0): the copy only, the
    /// live index is not touched, so this runs without its lock.
    fn compact(&mut self) {
        #[cfg(test)]
        IN_COMPACT.with(|h| {
            if let Some(f) = h.borrow().as_ref() {
                f();
            }
        });
        let mut map = vec![u32::MAX; self.names.len()];
        let mut names = Vec::new();
        for (old, (n, r)) in self.names.iter().zip(&self.refs).enumerate() {
            if *r > 0 {
                map[old] = names.len() as u32;
                names.push(n.clone());
            }
        }
        for f in &mut self.files {
            f.words = f.words.iter().map(|&w| map[w as usize]).collect();
        }
        self.refs = vec![1; names.len()];
        self.names = names;
    }

    /// How many words no file spells.
    fn dead(&self) -> usize {
        self.refs.iter().filter(|&&r| r == 0).count()
    }

    /// How many bytes [`Snapshot::encode`] gives.
    fn encoded_len(&self, root: &Path, head: &str) -> usize {
        #[cfg(test)]
        SIZE_WALKS.with(|n| n.set(n.get() + 1));
        let var = |mut v: u32| {
            let mut n = 1;
            while v >= 0x80 {
                v >>= 7;
                n += 1;
            }
            n
        };
        let mut n = MAGIC.len() + 4 + 4 + root.to_string_lossy().len() + 4 + head.len() + 4;
        n += self.names.iter().map(|w| 4 + w.len()).sum::<usize>() + 4;
        for f in &self.files {
            n += 4 + f.path.to_string_lossy().len();
            n += match &f.stamp {
                Some((_, time, _)) => {
                    1 + 8
                        + 1
                        + if time.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).is_some() {
                            12
                        } else {
                            0
                        }
                        + 24
                }
                None => 1,
            };
            n += 1 + 4;
            let mut last = 0;
            for &w in f.words.iter() {
                n += var(w - last);
                last = w;
            }
        }
        n + 8
    }

    /// The snapshot of `root` at `head` as a saved index, ending in a checksum of the rest.
    #[cfg(test)]
    fn encode(&self, root: &Path, head: &str) -> Vec<u8> {
        self.encode_sized(root, head, self.encoded_len(root, head))
    }

    /// [`Snapshot::encode`] with its size already worked out (`len`).
    fn encode_sized(&self, root: &Path, head: &str, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        out.extend_from_slice(MAGIC);
        put_u32(&mut out, FORMAT);
        put_str(&mut out, &root.to_string_lossy());
        put_str(&mut out, head);
        put_u32(&mut out, self.names.len() as u32);
        for n in &self.names {
            put_str(&mut out, n);
        }
        put_u32(&mut out, self.files.len() as u32);
        for f in &self.files {
            put_str(&mut out, &f.path.to_string_lossy());
            match &f.stamp {
                Some((size, time, more)) => {
                    out.push(1);
                    put_u64(&mut out, *size);
                    match time.and_then(|t| t.duration_since(UNIX_EPOCH).ok()) {
                        Some(d) => {
                            out.push(1);
                            put_u64(&mut out, d.as_secs());
                            put_u32(&mut out, d.subsec_nanos());
                        }
                        None => out.push(0),
                    }
                    for m in more {
                        put_u64(&mut out, *m as u64);
                    }
                }
                None => out.push(0),
            }
            out.push(f.trusted as u8);
            put_u32(&mut out, f.words.len() as u32);
            let mut last = 0;
            for &w in f.words.iter() {
                put_var(&mut out, w - last);
                last = w;
            }
        }
        let sum = checksum(&out);
        put_u64(&mut out, sum);
        out
    }
}

/// FNV-1a over `b`: a changed byte in a saved index makes it unread, never a word left out.
fn checksum(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf29ce484222325, |h, &x| {
        (h ^ x as u64).wrapping_mul(0x100000001b3)
    })
}

/// Writes `bytes` to `file`: aside first, then moved over; the aside copy goes on a failure.
fn write_file(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension(format!("tmp{}", std::process::id()));
    let done = std::fs::File::create(&tmp)
        .and_then(|mut f| f.write_all(bytes))
        .and_then(|_| std::fs::rename(&tmp, file));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// A saved index: its project root, its commit and the words; `None` when the file is missing,
/// of another format or cut short.
#[cfg(test)]
pub fn load(file: &Path) -> Option<(PathBuf, String, Words)> {
    load_within(file, MAX_COPY)
}

/// The most bytes of a saved index that are read: the cap for all copies, which no completed copy
/// passes (a larger file is no copy of ours).
const MAX_COPY: u64 = CAP;

/// All of `r` when it is no more than `max` bytes, reading no more than `max` and one (a file
/// may grow after its length was checked).
fn read_within(r: impl Read, max: u64, hint: u64) -> Option<Vec<u8>> {
    // what the file says it holds, and no more than `max`: the room is made for that and one
    // byte to tell a file that grew, so the buffer never doubles past what the budget counted
    let limit = hint.min(max);
    let mut bytes = Vec::with_capacity(limit.saturating_add(1) as usize);
    r.take(limit.saturating_add(1)).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

/// What a saved index may take in memory once decoded (its words, paths and id lists, with the
/// bytes read): a copy that would take more is no copy, and the files are read instead. The
/// saver refuses a copy over it with the same [`word_cost`], [`path_cost`] and [`ids_cost`] the
/// loader charges, so what is written is what can be read.
const DECODED_BUDGET: u64 = 256 << 20;

/// The memory a word of `len` bytes takes once decoded (held three times at the most: the map's
/// key, the list, the shared one).
fn word_cost(len: usize) -> u64 {
    len as u64 * 3 + 64
}

/// The memory a path of `len` bytes takes (four times at the most: the decoder's, the set's, the
/// record's, its index key).
fn path_cost(len: usize) -> u64 {
    len as u64 * 4 + 200
}

/// The memory `n` ids take (made, then copied into the shared list: twice at the peak).
fn ids_cost(n: usize) -> u64 {
    n as u64 * 8
}

#[cfg(test)]
thread_local! {
    /// Paths the loader made a `PathBuf` of (tests tell a path made before it was charged).
    static PATH_ALLOCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// [`load`] reading at most `max` bytes: a file past it is not read at all.
#[cfg(test)]
fn load_within(file: &Path, max: u64) -> Option<(PathBuf, String, Words)> {
    load_budgeted(file, max, DECODED_BUDGET, None)
}

/// [`load`] of a copy of `root` only: another project's copy is refused after its header, before
/// any record is decoded.
fn load_for(file: &Path, root: &Path) -> Option<(PathBuf, String, Words)> {
    load_budgeted(file, MAX_COPY, DECODED_BUDGET, Some(root))
}

/// [`load_within`] decoding to at most `budget` bytes of memory, counted before each record is
/// allocated.
fn load_budgeted(
    file: &Path,
    max: u64,
    budget: u64,
    expect: Option<&Path>,
) -> Option<(PathBuf, String, Words)> {
    let f = std::fs::File::open(file).ok()?;
    let len = f.metadata().ok()?.len();
    // (a file longer than the budget is not read: the bytes alone are charged)
    if len > max || len > budget {
        return None;
    }
    let bytes = read_within(f, max, len)?;
    // what is held so far: the room of the bytes read, then each word, path and id list, charged
    // from the borrowed bytes before it is made
    let mut used = len;
    let mut spend = |n: u64| {
        used = used.saturating_add(n);
        (used <= budget).then_some(())
    };
    spend(0)?;
    let (body, sum) = bytes.split_at(bytes.len().checked_sub(8)?);
    if checksum(body) != u64::from_le_bytes(sum.try_into().ok()?) {
        return None;
    }
    let mut r = Reader { b: body, at: 0 };
    if r.take(8)? != MAGIC || r.u32()? != FORMAT {
        return None;
    }
    // the header: a root path or a commit that is not one is no copy of ours, and another
    // project's copy is left after this, before a word or file of it is decoded
    let root = r.str()?;
    let head = r.str()?;
    if root.len() > 4096 || head.len() > 256 || expect.is_some_and(|e| e != Path::new(root)) {
        return None;
    }
    spend((root.len() + head.len()) as u64)?;
    let (root, head) = (PathBuf::from(root), head.to_string());
    let mut w = Words::default();
    // a count is a promise of that many records of 4 bytes at least: none past the bytes left
    let names = r.u32()? as usize;
    if names > r.left() / 4 {
        return None;
    }
    for k in 0..names {
        let n = r.str()?;
        spend(word_cost(n.len()))?;
        w.intern(n);
        // a word twice would shift every id after it
        if w.names.len() != k + 1 {
            return None;
        }
    }
    let (mut paths, mut entries) = (Vec::new(), Vec::new());
    let files = r.u32()? as usize;
    if files > r.left() / 6 {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    for _ in 0..files {
        let text = r.str()?;
        spend(path_cost(text.len()))?;
        #[cfg(test)]
        PATH_ALLOCS.with(|n| n.set(n.get() + 1));
        let path = PathBuf::from(text);
        if !seen.insert(path.clone()) {
            return None; // a file twice
        }
        let stamp = match r.flag()? {
            true => {
                let size = r.u64()?;
                let time = match r.flag()? {
                    true => {
                        let secs = r.u64()?;
                        let nanos = r.u32()?;
                        // a time that is no time of this system is no saved index
                        if nanos >= 1_000_000_000 {
                            return None;
                        }
                        Some(UNIX_EPOCH.checked_add(Duration::new(secs, nanos))?)
                    }
                    false => None,
                };
                let more = [r.u64()? as i64, r.u64()? as i64, r.u64()? as i64];
                Some((size, time, more))
            }
            false => None,
        };
        let trusted = r.flag()?;
        let n = r.u32()? as usize;
        // each id takes a byte at least and is a different word: a count past the bytes left or
        // the words is no index (and reserves nothing)
        if n > r.left() || n > w.names.len() {
            return None;
        }
        spend(ids_cost(n))?;
        let mut ids = Vec::with_capacity(n);
        let mut last = 0u32;
        for k in 0..n {
            let delta = r.var()?;
            // sorted and each once
            if k > 0 && delta == 0 {
                return None;
            }
            last = last.checked_add(delta)?;
            if last as usize >= w.names.len() {
                return None;
            }
            ids.push(last);
        }
        paths.push(path);
        entries.push((stamp, trusted, ids.into_boxed_slice()));
    }
    // nothing after the last file
    if r.left() != 0 {
        return None;
    }
    let batch: Vec<IdBatched> = paths
        .iter()
        .zip(entries)
        .map(|(p, e)| (p.as_path(), Some(e)))
        .collect();
    w.put_ids(batch);
    Some((root, head, w))
}

/// The saved index files of `root` in `dir`, newest first.
pub fn saved_of(dir: &Path, root: &Path) -> Vec<PathBuf> {
    let key = format!("{}-", project_key(root));
    let mut v: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with(&key) && n.ends_with(".words")
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    v.sort_by_key(|e| std::cmp::Reverse(e.0));
    v.into_iter().map(|(_, p)| p).collect()
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_str(out: &mut Vec<u8>, s: &str) {
    put_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}
fn put_var(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn str(&mut self) -> Option<&'a str> {
        let n = self.u32()? as usize;
        std::str::from_utf8(self.take(n)?).ok()
    }
    /// A byte that is 0 or 1.
    fn flag(&mut self) -> Option<bool> {
        match self.u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
    fn left(&self) -> usize {
        self.b.len() - self.at
    }
    fn var(&mut self) -> Option<u32> {
        let mut v = 0u32;
        for shift in (0..35).step_by(7) {
            let b = self.u8()?;
            // the fifth byte holds the last 4 bits of a `u32`: more would be cut off
            if shift == 28 && b & 0x70 != 0 {
                return None;
            }
            v |= ((b & 0x7f) as u32) << shift;
            if b & 0x80 == 0 {
                // a last byte of 0 after more bytes is a longer spelling of a shorter number
                return (b != 0 || shift == 0).then_some(v);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(w: &Words, word: &str) -> Vec<String> {
        let mut v: Vec<String> = w
            .files_with(word)
            .map(|p| p.display().to_string())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn a_word_lists_the_files_that_spell_it() {
        let mut w = Words::default();
        w.set(
            Path::new("/p/A.kt"),
            None,
            true,
            "val pendingLocationAttempt = 1 // note",
        );
        w.set(
            Path::new("/p/B.java"),
            None,
            true,
            "String getPendingLocationAttempt();",
        );
        assert_eq!(files(&w, "pendingLocationAttempt"), ["/p/A.kt"]);
        assert_eq!(files(&w, "getPendingLocationAttempt"), ["/p/B.java"]);
        assert_eq!(
            files(&w, "note"),
            ["/p/A.kt"],
            "comments count: more is safe"
        );
        assert!(files(&w, "pending").is_empty(), "whole words, not parts");
    }

    #[test]
    fn a_file_read_again_or_removed_leaves_no_old_words() {
        let mut w = Words::default();
        w.set(Path::new("/p/A.kt"), None, true, "foo bar");
        w.set(Path::new("/p/B.kt"), None, true, "foo");
        w.set(Path::new("/p/A.kt"), None, true, "bar baz");
        assert_eq!(files(&w, "foo"), ["/p/B.kt"]);
        w.remove(Path::new("/p/B.kt"));
        assert!(files(&w, "foo").is_empty());
        // a freed id taken again is that file's only
        w.set(Path::new("/p/C.kt"), None, true, "qux");
        assert_eq!(files(&w, "qux"), ["/p/C.kt"]);
        assert_eq!(files(&w, "bar"), ["/p/A.kt"]);
        assert_eq!(w.len(), 2);
    }

    #[test]
    fn a_saved_index_loads_with_its_words_stamps_and_commit() {
        let dir = std::env::temp_dir().join(format!("dl-words-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut w = Words::default();
        let t = UNIX_EPOCH + Duration::new(1_700_000_000, 5);
        let st: Stamp = (12, Some(t), [1, 2, 3]);
        w.set(Path::new("/p/A.kt"), Some(st), true, "alpha beta");
        w.set(Path::new("/p/B.kt"), None, false, "beta gamma");
        let file = cache_file(&dir, Path::new("/p"), "abc");
        save(&file, Path::new("/p"), "abc", &mut w).unwrap();
        let (root, head, back) = load(&file).unwrap();
        assert_eq!((root, head.as_str()), (PathBuf::from("/p"), "abc"));
        assert_eq!(files(&back, "beta"), ["/p/A.kt", "/p/B.kt"]);
        assert_eq!(back.stamp(Path::new("/p/A.kt")), Some((Some(&st), true)));
        assert_eq!(back.stamp(Path::new("/p/B.kt")), Some((None, false)));
        assert_eq!(saved_of(&dir, Path::new("/p")), std::slice::from_ref(&file));
        assert!(saved_of(&dir, Path::new("/q")).is_empty());
        // cut short or of another format: not read
        let bytes = std::fs::read(&file).unwrap();
        std::fs::write(&file, &bytes[..bytes.len() - 3]).unwrap();
        assert!(load(&file).is_none());
        let mut other = bytes.clone();
        other[8] = 99;
        std::fs::write(&file, &other).unwrap();
        assert!(load(&file).is_none());
        // the same with a checksum that fits: only the version tells
        reseal(&mut other);
        std::fs::write(&file, &other).unwrap();
        assert!(load(&file).is_none(), "another format, valid checksum");
        let mut same = bytes.clone();
        reseal(&mut same);
        std::fs::write(&file, &same).unwrap();
        assert!(load(&file).is_some(), "the control, resealed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_backticked_name_with_a_space_is_no_word() {
        assert!(is_word("foo_1"));
        assert!(!is_word("foo bar"));
        assert!(!is_word("1foo"));
    }

    /// Waits until the index says `want`.
    fn wait(w: &WordIndex, want: impl Fn(&Progress) -> bool) {
        let t = Instant::now();
        while !want(&w.progress()) {
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "stuck at {:?}",
                w.progress()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// `n` old Kotlin files in a new folder, the first spelling `alpha`.
    fn old_files(name: &str, n: usize) -> (PathBuf, Vec<PathBuf>) {
        let dir = std::env::temp_dir().join(format!("dl-wordindex-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let files: Vec<PathBuf> = (0..n)
            .map(|k| {
                let p = dir.join(format!("F{k:03}.kt"));
                let w = if k == 0 { "alpha" } else { "beta" };
                std::fs::write(&p, format!("val {w}{k} = 1 // {w}\n")).unwrap();
                old(&p);
                p
            })
            .collect();
        (dir, files)
    }

    fn old(p: &Path) {
        let back = SystemTime::now() - Duration::from_secs(10);
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(back)
            .unwrap();
    }

    #[test]
    fn the_project_index_is_read_in_chunks_and_saved_then_reopened_reading_only_changed_files() {
        let (dir, files) = old_files("reopen", CHUNK * 2 + 5);
        let cache = dir.join("cache");
        let never = Arc::new(|| false);
        let w = WordIndex::new(Some(cache.clone()), never.clone());
        w.open(&dir, files.clone());
        wait(&w, |p| *p == Progress::Ready);
        assert_eq!(w.lock().read, files.len());
        assert_eq!(files_of(&w, "alpha"), [files[0].clone()]);
        assert_eq!(saved_of(&cache, &dir).len(), 1, "saved when ready");
        // one file changes while the app is closed
        std::fs::write(&files[1], "val alpha1 = 2 // alpha alpha\n").unwrap();
        old(&files[1]);
        let again = WordIndex::new(Some(cache.clone()), never);
        again.open(&dir, files.clone());
        wait(&again, |p| *p == Progress::Ready);
        assert_eq!(again.lock().read, 1, "only the changed file is read");
        assert_eq!(
            files_of(&again, "alpha"),
            [files[0].clone(), files[1].clone()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn files_of(w: &WordIndex, word: &str) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = w
            .lock()
            .words()
            .files_with(word)
            .map(Path::to_path_buf)
            .collect();
        v.sort();
        v
    }

    #[test]
    fn reading_waits_while_memory_is_critical() {
        let (dir, files) = old_files("critical", 3);
        let critical = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let c = critical.clone();
        let w = WordIndex::new(
            None,
            Arc::new(move || c.load(std::sync::atomic::Ordering::SeqCst)),
        );
        w.open(&dir, files);
        wait(&w, |p| matches!(p, Progress::Paused { done: 0, total: 3 }));
        assert!(w.status().unwrap().contains("memory is critical"));
        assert_eq!(w.lock().read, 0);
        critical.store(false, std::sync::atomic::Ordering::SeqCst);
        wait(&w, |p| *p == Progress::Ready);
        assert_eq!(w.status(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_changed_file_is_read_again_and_another_project_drops_the_old_words() {
        let (dir, files) = old_files("changed", 2);
        let w = WordIndex::new(None, Arc::new(|| false));
        w.open(&dir, files.clone());
        wait(&w, |p| *p == Progress::Ready);
        // a branch checkout writes the file; the watcher tells the index
        std::fs::write(&files[1], "val gamma = 3\n").unwrap();
        w.changed(vec![files[1].clone()]);
        let t = Instant::now();
        while files_of(&w, "gamma").is_empty() {
            assert!(t.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            w.progress(),
            Progress::Ready,
            "a change does not make it not ready"
        );
        assert!(files_of(&w, "beta").is_empty(), "its old words are gone");
        w.close();
        assert_eq!(w.progress(), Progress::Idle);
        let t = Instant::now();
        while !files_of(&w, "gamma").is_empty() {
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "the index thread drops the words"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_modified_just_before_it_was_read_is_read_again_even_with_the_same_stamp() {
        // racy clean: a same-size edit in the same clock tick keeps every time the same
        let mut w = Words::default();
        let st: Stamp = (
            3,
            Some(UNIX_EPOCH + Duration::new(1_700_000_000, 0)),
            [1, 2, 3],
        );
        w.set(Path::new("/p/A.kt"), Some(st), false, "abc");
        let ids = w.ids_of(&["zzz".into()]);
        assert_eq!(w.spells(Path::new("/p/A.kt"), &st, &ids), None);
        w.set(Path::new("/p/A.kt"), Some(st), true, "abc");
        assert_eq!(w.spells(Path::new("/p/A.kt"), &st, &ids), Some(false));
        let moved: Stamp = (3, st.1, [1, 2, 4]);
        assert_eq!(
            w.spells(Path::new("/p/A.kt"), &moved, &ids),
            None,
            "a moved stamp"
        );
    }

    #[test]
    fn a_queued_open_of_an_older_project_leaves_none_of_its_words() {
        let (a, files_a) = old_files("older-a", 2);
        let (b, files_b) = old_files("older-b", 2);
        std::fs::write(&files_b[0], "val omega = 1\n").unwrap();
        old(&files_b[0]);
        // A has a saved copy, B none
        let cache = a.join("cache");
        let first = WordIndex::new(Some(cache.clone()), Arc::new(|| false));
        first.open(&a, files_a.clone());
        wait(&first, |p| *p == Progress::Ready);
        // A is held in the thread just before it reads its copy until B is queued; B is held
        // when it starts, and then none of A's words may be in the index
        let (entered_a, at_gate_a) = channel::<()>();
        let (release_a, released_a) = channel::<()>();
        let (entered_b, at_gate_b) = channel::<()>();
        let (release_b, released_b) = channel::<()>();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let gates = Mutex::new((entered_a, released_a, entered_b, released_b));
        let w = WordIndex::new(
            Some(cache),
            Arc::new(move || {
                let g = gates.lock().unwrap();
                match calls.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        let _ = g.0.send(());
                        let _ = g.1.recv_timeout(Duration::from_secs(20));
                    }
                    1 => {
                        let _ = g.2.send(());
                        let _ = g.3.recv_timeout(Duration::from_secs(20));
                    }
                    _ => {}
                }
                false
            }),
        );
        w.open(&a, files_a);
        at_gate_a.recv_timeout(Duration::from_secs(20)).expect("A reached its gate");
        w.open(&b, files_b.clone());
        release_a.send(()).unwrap();
        at_gate_b.recv_timeout(Duration::from_secs(20)).expect("B reached its gate");
        let leaked = files_of(&w, "alpha");
        release_b.send(()).unwrap();
        wait(&w, |p| *p == Progress::Ready);
        assert!(leaked.is_empty(), "A's words were in the index before B: {leaked:?}");
        assert_eq!(files_of(&w, "omega"), [files_b[0].clone()]);
        assert!(
            files_of(&w, "alpha").is_empty(),
            "nothing of the older project"
        );
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn a_saved_index_with_a_changed_byte_is_not_read() {
        let dir = std::env::temp_dir().join(format!("dl-words-flip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut w = Words::default();
        w.set(Path::new("/p/A.kt"), None, true, "alpha beta gamma");
        let file = cache_file(&dir, Path::new("/p"), "abc");
        save(&file, Path::new("/p"), "abc", &mut w).unwrap();
        let mut bytes = std::fs::read(&file).unwrap();
        assert!(load(&file).is_some());
        // r16 #6: `alpha` becomes `alphb`, another valid word of the same length in the same
        // place: only the checksum tells the copy changed
        let at = bytes.windows(5).position(|w| w == b"alpha").unwrap() + 4;
        bytes[at] = b'b';
        std::fs::write(&file, &bytes).unwrap();
        let changed = load(&file).is_none();
        reseal(&mut bytes);
        std::fs::write(&file, &bytes).unwrap();
        let resealed = load(&file).map(|(_, _, w)| {
            (w.files_with("alphb").count(), w.files_with("alpha").count())
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert!(changed, "the changed copy is not read");
        assert_eq!(resealed, Some((1, 0)), "with a checksum that fits it reads, as changed");
    }

    #[test]
    fn a_project_keeps_only_its_most_recently_used_copies() {
        let dir = std::env::temp_dir().join(format!("dl-words-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (root, cache) = (dir.join("proj"), dir.join("cache"));
        std::fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .current_dir(&root)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        let shared = Shared::default();
        let project = shared.begin(Some(Progress::Ready));
        let mut heads = Vec::new();
        let long_ago = SystemTime::now() - Duration::from_secs(3600);
        for k in 0..5 {
            git(&["commit", "-q", "--allow-empty", "-m", &format!("c{k}")]);
            heads.push(crate::git::head_sha(&root).unwrap());
            save_copy(Some(&cache), &root, &shared, project);
            // each copy's own time, a minute apart: never what the clock resolution makes of it
            std::fs::File::options()
                .write(true)
                .open(cache_file(&cache, &root, &heads[k]))
                .unwrap()
                .set_modified(long_ago + Duration::from_secs(60 * k as u64))
                .unwrap();
        }
        let left = saved_of(&cache, &root);
        assert_eq!(left.len(), 3, "the README says 3 copies: {left:?}");
        let newest: Vec<PathBuf> = heads[2..]
            .iter()
            .rev()
            .map(|h| cache_file(&cache, &root, h))
            .collect();
        assert_eq!(left, newest, "the oldest copies went, the newest stayed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_move_leaves_no_half_written_copy_and_prune_removes_stale_and_tmp_files() {
        let dir = std::env::temp_dir().join(format!("dl-words-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // the target is a folder: the move over it fails
        let target = dir.join("x.words");
        std::fs::create_dir_all(target.join("inside")).unwrap();
        assert!(write_file(&target, b"data").is_err());
        let names = |d: &Path| {
            let mut v: Vec<String> = std::fs::read_dir(d)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        };
        assert_eq!(names(&dir), ["x.words"]);
        std::fs::remove_dir_all(&target).unwrap();
        let now = SystemTime::now();
        for (n, days) in [
            ("000000000000000a-01.words", 40),
            ("000000000000000b-02.words", 1),
            ("000000000000000c-03.tmp9", 2),
            ("000000000000000d-04.tmp9", 0),
        ] {
            let p = dir.join(n);
            std::fs::write(&p, "x").unwrap();
            let t = now - Duration::from_secs(days * 24 * 3600 + 60);
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(t)
                .unwrap();
        }
        prune(&dir, now, u64::MAX);
        assert_eq!(names(&dir), ["000000000000000b-02.words", "000000000000000d-04.tmp9"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_batch_of_changed_files_gives_the_same_index_as_one_at_a_time() {
        // review r2 m2: a checkout's many files go in with one pass over each word's list
        let texts: Vec<(String, String)> = (0..40)
            .map(|k| {
                (
                    format!("/p/F{k}.kt"),
                    format!("val common = {k} // w{k} w{}", k % 3),
                )
            })
            .collect();
        let mut one = Words::default();
        let mut batch = Words::default();
        for (p, t) in &texts {
            one.set(Path::new(p), None, true, t);
            batch.set(Path::new(p), None, true, t);
        }
        // half of them change, two are gone
        let changed: Vec<(String, Option<String>)> = (0..20)
            .map(|k| {
                let p = format!("/p/F{}.kt", k * 2);
                (
                    p,
                    (k % 10 != 0).then(|| format!("val other = {k} // w{}", k % 4)),
                )
            })
            .collect();
        for (p, t) in &changed {
            match t {
                Some(t) => one.set(Path::new(p), None, true, t),
                None => one.remove(Path::new(p)),
            }
        }
        let split: Vec<(&Path, Option<Vec<&str>>)> = changed
            .iter()
            .map(|(p, t)| {
                (
                    Path::new(p.as_str()),
                    t.as_ref().map(|t| words_of(t).into_iter().collect()),
                )
            })
            .collect();
        let items: Vec<Batched> = split
            .iter()
            .map(|(p, w)| (*p, w.as_ref().map(|w| (None, true, w.as_slice()))))
            .collect();
        batch.put_batch(&items);
        for word in ["common", "other", "w0", "w1", "w2", "w3", "val"] {
            let mut a: Vec<_> = one.files_with(word).collect();
            let mut b: Vec<_> = batch.files_with(word).collect();
            a.sort();
            b.sort();
            assert_eq!(a, b, "{word}");
        }
        assert_eq!(one.len(), batch.len());
        for (id, name) in batch.names.iter().enumerate() {
            let spelling = batch
                .files
                .iter()
                .flatten()
                .filter(|f| f.words.binary_search(&(id as u32)).is_ok())
                .count();
            assert_eq!(batch.refs[id] as usize, spelling, "the count of {name}");
        }
    }

    #[test]
    fn a_save_drops_words_no_file_spells_any_more() {
        // review r2 m3
        let dir = std::env::temp_dir().join(format!("dl-words-compact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut w = Words::default();
        let many: String = (0..100).map(|k| format!("gone{k} ")).collect();
        w.set(Path::new("/p/A.kt"), None, true, &many);
        w.set(Path::new("/p/A.kt"), None, true, "kept alpha");
        w.set(Path::new("/p/B.kt"), None, true, "alpha beta");
        let file = cache_file(&dir, Path::new("/p"), "abc");
        save(&file, Path::new("/p"), "abc", &mut w).unwrap();
        let (_, _, back) = load(&file).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(back.names.len(), 3, "only kept, alpha and beta");
        let mut a: Vec<_> = back.files_with("alpha").collect();
        a.sort();
        assert_eq!(a, [Path::new("/p/A.kt"), Path::new("/p/B.kt")]);
        assert_eq!(
            back.files_with("beta").collect::<Vec<_>>(),
            [Path::new("/p/B.kt")]
        );
        assert!(back.files_with("gone1").next().is_none());
    }

    #[test]
    fn prune_keeps_unrelated_files_in_the_word_cache_directory() {
        // r16 #5: a shared cache folder; only files named like ours are removed
        let dir = std::env::temp_dir().join(format!("dl-words-others-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = SystemTime::now();
        let ours_old = "00000000000000aa-0123abcd.words";
        let ours_tmp = "00000000000000bb-0123abcd.tmp42";
        let others = [
            "notes.words",
            "export.tmp-backup",
            "readme.tmp",
            "00000000000000cc-notahex!.words",
            "0000000000000dd-0123.words",
            "00000000000000ee-0123.tmp",
        ];
        for n in others.iter().chain(&[ours_old, ours_tmp]) {
            let p = dir.join(n);
            std::fs::write(&p, "x").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(now - Duration::from_secs(40 * 24 * 3600))
                .unwrap();
        }
        // a folder named like a copy is not a file of ours either
        std::fs::create_dir_all(dir.join("00000000000000ff-01.words")).unwrap();
        prune(&dir, now, 1);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        let _ = std::fs::remove_dir_all(&dir);
        let mut want: Vec<String> = others.iter().map(|s| s.to_string()).collect();
        want.push("00000000000000ff-01.words".into());
        want.sort();
        assert_eq!(left, want, "only our stale copy and temp file went");
    }

    #[test]
    fn saved_copies_past_the_size_cap_go_oldest_first() {
        // review r2 m3
        let dir = std::env::temp_dir().join(format!("dl-words-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = SystemTime::now();
        let n = |c: char| format!("{}-ab.words", c.to_string().repeat(16));
        for (n, hours) in [(n('a'), 3), (n('b'), 2), (n('c'), 1)] {
            let p = dir.join(n);
            std::fs::write(&p, vec![0u8; 400]).unwrap();
            let t = now - Duration::from_secs(hours * 3600);
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(t)
                .unwrap();
        }
        prune(&dir, now, 900);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(left, [n('b'), n('c')]);
    }

    #[test]
    fn the_same_file_twice_in_one_batch_leaves_only_the_last() {
        // review r3 minor 1
        let mut w = Words::default();
        let (a, b) = (["alpha"], ["beta"]);
        w.put_batch(&[
            (Path::new("/p/A.kt"), Some((None, true, a.as_slice()))),
            (Path::new("/p/A.kt"), Some((None, true, b.as_slice()))),
        ]);
        assert!(files_in(&w, "alpha").is_empty(), "the last wins");
        assert_eq!(files_in(&w, "beta"), [Path::new("/p/A.kt")]);
        w.remove(Path::new("/p/A.kt"));
        assert!(files_in(&w, "beta").is_empty());
        assert_eq!(w.files.iter().flatten().count(), 0, "no ghost entry");
    }

    fn files_in<'a>(w: &'a Words, word: &str) -> Vec<&'a Path> {
        w.files_with(word).collect()
    }

    #[test]
    fn open_and_close_do_not_wait_while_the_index_thread_holds_the_words() {
        // review r3 minor 2: the window calls them
        let (dir, files) = old_files("nowait", 2);
        let w = Arc::new(WordIndex::new(None, Arc::new(|| false)));
        w.open(&dir, files.clone());
        wait(&w, |p| *p == Progress::Ready);
        let (tx, rx) = channel();
        let (release, released) = channel::<()>();
        let held = w.clone();
        // the words stay held until the calls are back; the deadline only cleans up
        let holder = std::thread::spawn(move || {
            let g = held.lock();
            tx.send(()).unwrap();
            let _ = released.recv_timeout(Duration::from_secs(120));
            drop(g);
        });
        rx.recv().unwrap();
        let (done, back) = channel();
        let caller = w.clone();
        std::thread::spawn(move || {
            caller.open(&dir, files);
            caller.close();
            let _ = done.send(dir);
        });
        let finished = back.recv_timeout(Duration::from_secs(60));
        release.send(()).unwrap();
        holder.join().unwrap();
        let dir = finished.expect("open and close came back while the words were held");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_late_progress_of_an_older_project_is_not_shown() {
        // review r3 minor 3
        let s = Shared::default();
        s.project.store(2, Ordering::SeqCst);
        s.set_progress_if(1, Progress::Reading { done: 1, total: 2 });
        assert_eq!(*s.progress.lock().unwrap(), None);
        s.set_progress_if(2, Progress::Ready);
        assert_eq!(*s.progress.lock().unwrap(), Some(Progress::Ready));
    }

    #[test]
    fn a_clean_reopen_marks_the_copy_as_used() {
        // review r3 minor 8: pruning by age counts from the last use, not the last save
        let (dir, files) = old_files("touch", 2);
        let cache = dir.join("cache");
        let w = WordIndex::new(Some(cache.clone()), Arc::new(|| false));
        w.open(&dir, files.clone());
        wait(&w, |p| *p == Progress::Ready);
        let copy = saved_of(&cache, &dir).remove(0);
        let month = SystemTime::now() - Duration::from_secs(40 * 24 * 3600);
        std::fs::File::options()
            .write(true)
            .open(&copy)
            .unwrap()
            .set_modified(month)
            .unwrap();
        let again = WordIndex::new(Some(cache.clone()), Arc::new(|| false));
        again.open(&dir, files);
        wait(&again, |p| *p == Progress::Ready);
        let time = std::fs::metadata(&copy).unwrap().modified().unwrap();
        let (read, copies) = (again.lock().read, saved_of(&cache, &dir).len());
        let _ = std::fs::remove_dir_all(&dir);
        // a clean reopen: no file read again and no new copy, only the old one touched
        assert_eq!(read, 0, "no source file was read");
        assert_eq!(copies, 1, "no copy was written");
        assert!(
            time > month + Duration::from_secs(24 * 3600),
            "touched on the reopen"
        );
    }

    #[test]
    fn a_file_reported_changed_many_times_is_read_once() {
        // review r3 minor 1: the change queue keeps each path once
        let (dir, files) = old_files("dedupe", 2);
        let critical = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let c = critical.clone();
        let w = WordIndex::new(None, Arc::new(move || c.load(Ordering::SeqCst)));
        w.open(&dir, files.clone());
        // memory is critical: nothing is read while the reports come in
        wait(&w, |p| matches!(p, Progress::Paused { .. }));
        let f = files[0].clone();
        w.changed(vec![f.clone(), f.clone()]);
        w.changed(vec![f.clone()]);
        // a third file last: the worker has taken every report once the total says three
        w.changed(vec![dir.join("Extra.kt")]);
        wait(&w, |p| matches!(p, Progress::Paused { total: 3, .. }));
        critical.store(false, Ordering::SeqCst);
        wait(&w, |p| *p == Progress::Ready);
        let read = w.lock().read;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read, 3, "each file once");
    }

    /// Puts a checksum that fits at the end of `bytes` (its last 8 bytes are replaced).
    fn reseal(bytes: &mut [u8]) {
        let n = bytes.len() - 8;
        let sum = checksum(&bytes[..n]);
        bytes[n..].copy_from_slice(&sum.to_le_bytes());
    }

    /// A saved index by hand: `names`, then each file as (path, id count, id bytes).
    fn crafted_files(names: &[&str], files: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        put_u32(&mut out, FORMAT);
        put_str(&mut out, "/p");
        put_str(&mut out, "abc");
        put_u32(&mut out, names.len() as u32);
        for n in names {
            put_str(&mut out, n);
        }
        put_u32(&mut out, files.len() as u32);
        for (path, n, ids) in files {
            put_str(&mut out, path);
            out.push(0);
            out.push(1);
            put_u32(&mut out, *n);
            out.extend_from_slice(ids);
        }
        out.extend_from_slice(&[0; 8]);
        reseal(&mut out);
        out
    }

    /// A saved index by hand: one word, one file with `var` as its id list; `tail` follows the
    /// last file, `time` is the file's stamp time (secs, nanos) and `trusted` its trust byte.
    fn crafted(var: &[u8], tail: &[u8], time: Option<(u64, u32)>, trusted: u8) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        put_u32(&mut out, FORMAT);
        put_str(&mut out, "/p");
        put_str(&mut out, "abc");
        put_u32(&mut out, 1);
        put_str(&mut out, "alpha");
        put_u32(&mut out, 1);
        put_str(&mut out, "/p/A.kt");
        match time {
            Some((secs, nanos)) => {
                out.push(1);
                put_u64(&mut out, 7);
                out.push(1);
                put_u64(&mut out, secs);
                put_u32(&mut out, nanos);
                for _ in 0..3 {
                    put_u64(&mut out, 0);
                }
            }
            None => out.push(0),
        }
        out.push(trusted);
        put_u32(&mut out, 1);
        out.extend_from_slice(var);
        out.extend_from_slice(tail);
        let sum = checksum(&out);
        put_u64(&mut out, sum);
        out
    }

    fn load_bytes(name: &str, bytes: &[u8], max: u64) -> Option<(PathBuf, String, Words)> {
        let dir = std::env::temp_dir().join(format!("dl-words-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("x.words");
        std::fs::write(&file, bytes).unwrap();
        let got = load_within(&file, max);
        let _ = std::fs::remove_dir_all(&dir);
        got
    }

    #[test]
    fn a_saved_index_that_is_malformed_in_any_field_is_not_read_and_never_panics() {
        // r5 #10: each record is checked, not only the checksum
        let ok = |b: &[u8]| load_bytes("ok", b, u64::MAX).is_some();
        assert!(ok(&crafted(&[0], &[], None, 1)), "the control loads");
        assert!(ok(&crafted(&[0], &[], Some((1_700_000_000, 5)), 0)));
        assert!(!ok(&crafted(&[0], &[0], None, 1)), "bytes after the last file");
        assert!(
            !ok(&crafted(&[0x80, 0x80, 0x80, 0x80, 0x10], &[], None, 1)),
            "a fifth varint byte with bits past 32"
        );
        assert!(
            !ok(&crafted(&[0x80, 0x00], &[], None, 1)),
            "a longer spelling of 0"
        );
        assert!(!ok(&crafted(&[0], &[], Some((u64::MAX, 0)), 1)), "a time past the clock");
        assert!(
            !ok(&crafted(&[0], &[], Some((1, 1_500_000_000)), 1)),
            "more than a second of nanoseconds"
        );
        assert!(!ok(&crafted(&[0], &[], None, 2)), "a trust byte that is no flag");
        assert!(!ok(&crafted(&[5], &[], None, 1)), "an id past the words");
    }

    #[test]
    fn a_saved_index_past_the_byte_budget_is_not_read() {
        // r5 #10: the file is not read into memory past the budget
        let bytes = crafted(&[0], &[], None, 1);
        let len = bytes.len() as u64;
        assert!(load_bytes("budget-ok", &bytes, len).is_some());
        assert!(load_bytes("budget-over", &bytes, len - 1).is_none());
    }

    #[test]
    fn a_saved_index_with_a_repeated_word_file_or_id_or_a_count_past_its_words_is_not_read() {
        // r6 #4: the schema is checked, and no count reserves more than the bytes can hold
        let ok = |b: &[u8]| load_bytes("schema", b, u64::MAX).is_some();
        assert!(ok(&crafted_files(&["a", "b"], &[("/p/A.kt", 2, &[0, 1])])), "the control");
        assert!(!ok(&crafted_files(&["a", "a"], &[("/p/A.kt", 1, &[0])])), "a word twice");
        assert!(
            !ok(&crafted_files(&["a"], &[("/p/A.kt", 1, &[0]), ("/p/A.kt", 1, &[0])])),
            "a file twice"
        );
        assert!(!ok(&crafted_files(&["a", "b"], &[("/p/A.kt", 2, &[0, 0])])), "an id twice");
        assert!(
            !ok(&crafted_files(&["a", "b"], &[("/p/A.kt", 3, &[0, 1, 1])])),
            "more ids than words"
        );
        // 100 million ids promised by a few bytes: refused before anything is reserved
        assert!(!ok(&crafted_files(&["a"], &[("/p/A.kt", 100_000_000, &[0, 0])])));
    }

    #[test]
    fn an_oversized_save_leaves_every_copy_in_place() {
        // r6 #3: a copy past the budget is not written, and no older copy goes for it
        let dir = std::env::temp_dir().join(format!("dl-words-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = Path::new("/p");
        let shared = Shared::default();
        let project = shared.begin(Some(Progress::Ready));
        shared.lock().words.set(Path::new("/p/A.kt"), None, true, "alpha beta");
        save_copy_within(Some(&dir), root, &shared, project, u64::MAX, u64::MAX);
        let file = cache_file(&dir, root, "");
        let kept = std::fs::read(&file).unwrap();
        let other = dir.join(format!("{}-fff.words", project_key(root)));
        std::fs::write(&other, b"an older copy").unwrap();
        // the words grow past the budget
        let many: String = (0..200).map(|k| format!("word{k} ")).collect();
        shared.lock().words.set(Path::new("/p/B.kt"), None, true, &many);
        save_copy_within(Some(&dir), root, &shared, project, kept.len() as u64, u64::MAX);
        let (now, older) = (std::fs::read(&file).unwrap(), std::fs::read(&other).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(now, kept, "the copy of that commit is the old one");
        assert_eq!(older, b"an older copy");
    }

    #[test]
    fn a_copy_past_the_cap_alone_costs_the_others_nothing() {
        // r6 #3: pruning counts only the copies it keeps
        let dir = std::env::temp_dir().join(format!("dl-words-cap2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = SystemTime::now();
        let n = |c: char| format!("{}-ab.words", c.to_string().repeat(16));
        for (n, size, hours) in [(n('a'), 60, 3), (n('b'), 60, 2), (n('f'), 300, 1)] {
            let p = dir.join(n);
            std::fs::write(&p, vec![0u8; size]).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(now - Duration::from_secs(hours * 3600))
                .unwrap();
        }
        prune(&dir, now, 200);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(left, [n('a'), n('b')]);
    }

    #[test]
    fn no_saved_copy_is_decoded_while_memory_is_critical() {
        // r6 #4: the restore waits for memory like the reading does
        let (dir, files) = old_files("critical-restore", 2);
        let cache = dir.join("cache");
        let first = WordIndex::new(Some(cache.clone()), Arc::new(|| false));
        first.open(&dir, files.clone());
        wait(&first, |p| *p == Progress::Ready);
        drop(first);
        let critical = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let c = critical.clone();
        let w = WordIndex::new(Some(cache), Arc::new(move || c.load(Ordering::SeqCst)));
        w.open(&dir, files.clone());
        wait(&w, |p| matches!(p, Progress::Paused { .. }));
        let restored = w.lock().words().stamp(&files[0]).is_some();
        let tried = w.shared.restores.load(Ordering::SeqCst);
        critical.store(false, Ordering::SeqCst);
        wait(&w, |p| *p == Progress::Ready);
        let tried_after = w.shared.restores.load(Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!restored, "nothing of the saved copy was decoded");
        assert_eq!(tried, 0, "the loader was not called while memory was critical");
        assert_eq!(tried_after, 1, "and was called once it cleared");
    }

    #[test]
    fn a_deleted_folder_named_alone_leaves_the_index_and_the_saved_copy() {
        // r6 #7: only the folder is reported; its files go, and the next copy has none of them
        let (dir, files) = old_files("gone-dir", 2);
        let legacy = dir.join("legacy");
        std::fs::create_dir_all(&legacy).unwrap();
        let inside = legacy.join("Old.kt");
        std::fs::write(&inside, "val omega = 1\n").unwrap();
        old(&inside);
        let mut all = files.clone();
        all.push(inside.clone());
        let cache = dir.join("cache");
        let w = WordIndex::new(Some(cache.clone()), Arc::new(|| false))
            .with_save_after(Duration::from_millis(100));
        w.open(&dir, all);
        wait(&w, |p| *p == Progress::Ready);
        assert_eq!(files_of(&w, "omega"), std::slice::from_ref(&inside));
        std::fs::remove_dir_all(&legacy).unwrap();
        w.gone_under(vec![legacy]);
        let t = Instant::now();
        while !files_of(&w, "omega").is_empty() {
            assert!(t.elapsed() < Duration::from_secs(20), "still indexed");
            std::thread::sleep(Duration::from_millis(5));
        }
        // the next copy is written by the index thread itself, after a quiet moment
        let t = Instant::now();
        let back = loop {
            let copy = saved_of(&cache, &dir).into_iter().next().and_then(|f| load(&f));
            if let Some((_, _, back)) = copy
                && !back.by_path.contains_key(&inside)
            {
                break back;
            }
            assert!(t.elapsed() < Duration::from_secs(10), "no copy without the folder was saved");
            std::thread::sleep(Duration::from_millis(10));
        };
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!back.by_path.contains_key(&inside), "no record of the deleted file");
        assert_eq!(back.len(), 2);
    }

    #[test]
    fn a_save_drops_the_dead_words_only_past_a_quarter_of_them() {
        // r6 #8: through the production save, below and above its threshold
        let root = Path::new("/p");
        for (dead, kept_words) in [(1usize, 8usize), (1, 3), (40, 3)] {
            let dir = std::env::temp_dir().join(format!("dl-words-q{dead}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let shared = Shared::default();
            let project = shared.begin(Some(Progress::Ready));
            {
                let mut i = shared.lock();
                let gone: String = (0..dead).map(|k| format!("gone{k} ")).collect();
                let kept: String = (0..kept_words).map(|k| format!("kept{k} ")).collect();
                i.words.set(Path::new("/p/A.kt"), None, true, &gone);
                i.words.set(Path::new("/p/A.kt"), None, true, &kept);
            }
            save_copy(Some(&dir), root, &shared, project);
            let (_, _, back) = load(&cache_file(&dir, root, "")).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            let want = if dead * 4 > dead + kept_words { kept_words } else { dead + kept_words };
            assert_eq!(back.names.len(), want, "{dead} dead of {}", dead + kept_words);
        }
    }

    #[test]
    fn batch_replacements_keep_exact_live_word_counts() {
        // r6 #5, r16 #7: 12,000 files that all spell the same 30 words, put in 64 at a time,
        // then a batch of them replaced; the counts are checked while the files are in
        let common: Vec<String> = (0..30).map(|k| format!("common{k}")).collect();
        let mut w = Words::default();
        let t = Instant::now();
        let paths: Vec<PathBuf> = (0..12_000).map(|k| PathBuf::from(format!("/p/F{k}.kt"))).collect();
        let uniq: Vec<String> = (0..12_000).map(|k| format!("only{k}")).collect();
        let put = |w: &mut Words, paths: &[PathBuf], names: &[String]| {
            let words: Vec<Vec<&str>> = names
                .iter()
                .map(|n| common.iter().map(String::as_str).chain([n.as_str()]).collect())
                .collect();
            let batch: Vec<Batched> = paths
                .iter()
                .zip(&words)
                .map(|(p, w)| (p.as_path(), Some((None, true, w.as_slice()))))
                .collect();
            w.put_batch(&batch);
        };
        for (chunk, names) in paths.chunks(64).zip(uniq.chunks(64)) {
            put(&mut w, chunk, names);
        }
        println!("12000 files put in: {:?}", t.elapsed());
        let count = |w: &Words, n: &str| w.ids.get(n).map_or(0, |&id| w.refs[id as usize]);
        assert_eq!(w.len(), 12_000);
        assert_eq!(count(&w, "common7"), 12_000);
        assert_eq!((count(&w, "only0"), count(&w, "only11999")), (1, 1));
        // the first 64 files are put in again with other own words: shared counts stay
        let again: Vec<String> = (0..64).map(|k| format!("again{k}")).collect();
        put(&mut w, &paths[..64], &again);
        assert_eq!(w.len(), 12_000);
        assert_eq!(count(&w, "common7"), 12_000, "a replaced file is counted once");
        assert_eq!((count(&w, "only0"), count(&w, "only63")), (0, 0), "the old words left");
        assert_eq!((count(&w, "again0"), count(&w, "only64")), (1, 1));
        let ids = w.ids_of(&["common7".to_string()]);
        let stamp: Stamp = (1, None, [0; 3]);
        assert_eq!(w.spells(&paths[5], &stamp, &ids), None, "no stamp: read again");
        // everything out again: no word is left spelled
        let out: Vec<Batched> = paths.iter().map(|p| (p.as_path(), None)).collect();
        w.put_batch(&out);
        assert_eq!(w.len(), 0);
        assert_eq!(w.dead(), w.names.len(), "each count is back to 0");
    }

    #[test]
    fn removing_the_last_pending_folder_reaches_ready() {
        // r7 m1: the only file still to read is under a folder that is deleted while paused
        let dir = std::env::temp_dir().join(format!("dl-words-last-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let legacy = dir.join("legacy");
        std::fs::create_dir_all(&legacy).unwrap();
        let only = legacy.join("A.kt");
        std::fs::write(&only, "val alpha = 1\n").unwrap();
        old(&only);
        let w = WordIndex::new(None, Arc::new(|| true));
        w.open(&dir, vec![only]);
        wait(&w, |p| matches!(p, Progress::Paused { done: 0, total: 1 }));
        w.gone_under(vec![legacy]);
        wait(&w, |p| *p == Progress::Ready);
        let read = w.lock().read;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read, 0, "nothing was read");
    }

    #[test]
    fn exact_pending_deletions_do_not_walk_the_queue() {
        // r16 #3: 5,000 files wait (paused); 1,000 of them are deleted, one report each
        let (dir, files) = old_files("exact-gone", 1);
        let critical = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let c = critical.clone();
        let w = WordIndex::new(None, Arc::new(move || c.load(Ordering::SeqCst)));
        w.open(&dir, files);
        wait(&w, |p| matches!(p, Progress::Paused { .. }));
        let waiting: Vec<PathBuf> = (0..5_000).map(|k| dir.join(format!("N{k}.kt"))).collect();
        w.changed(waiting.clone());
        for p in waiting.iter().step_by(5) {
            w.gone_files(vec![p.clone()]);
        }
        w.barrier();
        let scanned = w.shared.queue_scanned.load(Ordering::SeqCst);
        critical.store(false, Ordering::SeqCst);
        wait(&w, |p| *p == Progress::Ready);
        let read = w.lock().read;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(scanned, 0, "no walk of the queue");
        assert_eq!(read, 4_001, "the deleted files are not read, the rest once");
    }

    #[test]
    fn a_cancelled_file_is_passed_over_and_a_new_report_of_it_reads_it_once() {
        // r16 #3: the queue drops exact paths by hash and skips their entries later
        let paths: Vec<PathBuf> = (0..5_000).map(|k| PathBuf::from(format!("/p/N{k}.kt"))).collect();
        let mut q = Queue::new(paths.clone());
        for p in paths.iter().step_by(5) {
            q.cancel([p]);
        }
        assert_eq!(q.scanned, 0, "no walk of the queue");
        assert_eq!(q.len(), 4_000);
        q.report(vec![paths[0].clone()]);
        assert_eq!(q.len(), 4_001);
        let all = q.take(10_000);
        assert!(q.is_empty());
        // the one reported again goes after the waiting ones, like any new report
        let want: Vec<PathBuf> = paths
            .iter()
            .enumerate()
            .filter(|(k, _)| k % 5 != 0)
            .map(|(_, p)| p.clone())
            .chain([paths[0].clone()])
            .collect();
        assert_eq!(all, want, "in order, each once");
    }

    #[test]
    fn many_single_path_reports_each_file_is_read_once() {
        // r7 m3: 10,000 distinct files reported one at a time while the worker is paused
        let (dir, files) = old_files("burst", 1);
        let critical = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let c = critical.clone();
        let w = WordIndex::new(None, Arc::new(move || c.load(Ordering::SeqCst)));
        w.open(&dir, files);
        wait(&w, |p| matches!(p, Progress::Paused { .. }));
        for k in 0..10_000 {
            w.changed(vec![dir.join(format!("N{k}.kt"))]);
        }
        wait(&w, |p| matches!(p, Progress::Paused { total, .. } if *total >= 10_001));
        critical.store(false, Ordering::SeqCst);
        wait(&w, |p| *p == Progress::Ready);
        let read = w.lock().read;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read, 10_001, "each file once");
    }

    /// A reader of endless bytes that counts what was taken.
    struct Endless(std::sync::Arc<std::sync::atomic::AtomicU64>);
    impl Read for Endless {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.fetch_add(buf.len() as u64, Ordering::SeqCst);
            buf.fill(1);
            Ok(buf.len())
        }
    }

    #[test]
    fn a_file_that_grows_after_its_length_was_checked_is_read_no_further_than_the_budget() {
        // r7 m4: the budget bounds the read itself, not only the length asked first
        let taken = Arc::new(AtomicU64::new(0));
        assert!(read_within(Endless(taken.clone()), 1000, 100).is_none());
        // `take` hands the reader at most the budget and one byte, in buffer-sized reads
        // the file said 100 bytes: one more is asked for, and no buffer past that is made
        assert!(taken.load(Ordering::SeqCst) <= 101 + 64, "{} bytes", taken.load(Ordering::SeqCst));
        // a short file with a large ceiling: room for what it said and one byte, not for the ceiling
        let short = read_within(&[7u8; 50][..], 200 << 20, 100).unwrap();
        assert!(short.capacity() <= 101, "room for {} bytes", short.capacity());
        assert_eq!(read_within(&b"abc"[..], 3, 3).as_deref(), Some(&b"abc"[..]));
        assert!(read_within(&b"abcd"[..], 3, 3).is_none());
    }

    #[test]
    fn a_snapshot_shares_the_words_and_encodes_the_size_it_says() {
        // r8 #10: the copy under the lock holds reference counts; the size is worked out after
        let mut w = Words::default();
        let t = UNIX_EPOCH + Duration::new(1_700_000_000, 5);
        w.set(Path::new("/p/A.kt"), Some((12, Some(t), [1, 2, 3])), true, "alpha beta gamma");
        w.set(Path::new("/p/B.kt"), None, false, "beta delta");
        w.set(Path::new("/p/C.kt"), Some((3, None, [0; 3])), true, "gamma");
        let snap = w.snapshot();
        let first = w.files.iter().flatten().next().unwrap();
        assert!(Arc::ptr_eq(&first.words, &snap.files[0].words), "the ids are shared");
        assert!(Arc::ptr_eq(&first.path, &snap.files[0].path), "the path is shared");
        assert!(Arc::ptr_eq(&w.names[0], &snap.names[0]), "the words are shared");
        let bytes = snap.encode(Path::new("/p"), "abc");
        assert_eq!(snap.encoded_len(Path::new("/p"), "abc"), bytes.len());
        // later changes to the index leave the snapshot as it was
        w.set(Path::new("/p/D.kt"), None, true, "epsilon");
        assert_eq!(snap.encode(Path::new("/p"), "abc"), bytes);
    }

    #[cfg(unix)]
    #[test]
    fn an_old_mtime_with_a_new_ctime_is_not_trusted() {
        // r8 #4: setting a file's modification time back does not set its change time back
        let now = UNIX_EPOCH + Duration::from_secs(10_000);
        let st = |m: u64, c: i64| -> Stamp {
            (1, Some(UNIX_EPOCH + Duration::from_secs(m)), [7, c, 0])
        };
        assert!(trusted_stamp(&st(100, 100), now, true));
        assert!(!trusted_stamp(&st(100, 9_999), now, true), "mtime put back, ctime new");
        assert!(trusted_stamp(&st(100, 9_999), now, false), "mtime alone, as in tests");
        assert!(!trusted_stamp(&st(100, -1), now, true), "an unusable ctime");
        assert!(!trusted_stamp(&(1, None, [7, 100, 0]), now, true), "no mtime");
    }

    #[test]
    fn a_file_that_changed_while_it_was_read_is_not_trusted() {
        // r8 #4: the stamp is taken again after the body
        let dir = std::env::temp_dir().join(format!("dl-words-reread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("A.kt");
        std::fs::write(&p, "val a = 1
").unwrap();
        let (st, _) = disk_stamp(&p).unwrap();
        assert!(unchanged_since(&p, &st));
        std::fs::write(&p, "val a = 12345
").unwrap();
        let again = unchanged_since(&p, &st);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!again);
    }

    #[test]
    fn reports_for_files_already_waiting_leave_them_in_place_and_scan_nothing() {
        // r9 #4: 10,000 files wait and each is reported again, one report at a time
        let paths: Vec<PathBuf> = (0..10_000).map(|k| PathBuf::from(format!("/p/N{k}.kt"))).collect();
        let mut q = Queue::new(paths.clone());
        for p in &paths {
            q.report(vec![p.clone()]);
        }
        q.report(vec![PathBuf::from("/p/Last.kt")]);
        assert_eq!(q.scanned, 0, "no walk of the queue");
        assert_eq!(q.len(), 10_001, "each file once");
        // the new one goes after the waiting ones, which keep their order
        assert_eq!(q.take(2), [paths[0].clone(), paths[1].clone()]);
        assert_eq!(q.take(20_000).last(), Some(&PathBuf::from("/p/Last.kt")));
        assert!(q.is_empty());
    }

    #[test]
    fn a_second_open_under_critical_memory_reads_nothing_until_a_fresh_check_clears_it() {
        // r9 #3: A's poll is recent when B opens; B must not use it
        let (a, files_a) = old_files("crit-a", 2);
        let (b, files_b) = old_files("crit-b", 2);
        let critical = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let c = critical.clone();
        let w = WordIndex::new(None, Arc::new(move || c.load(Ordering::SeqCst)));
        w.open(&a, files_a);
        wait(&w, |p| *p == Progress::Ready);
        let before = w.lock().read;
        critical.store(true, Ordering::SeqCst);
        w.open(&b, files_b);
        wait(&w, |p| matches!(p, Progress::Paused { .. }));
        let read = w.lock().read - before;
        critical.store(false, Ordering::SeqCst);
        wait(&w, |p| *p == Progress::Ready);
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
        assert_eq!(read, 0, "nothing of B was read while memory was critical");
    }

    #[test]
    fn a_clean_reopen_after_a_deletion_while_closed_writes_the_trimmed_copy_again() {
        // r9 #5
        let (dir, files) = old_files("trimmed", 2);
        let legacy = dir.join("legacy");
        std::fs::create_dir_all(&legacy).unwrap();
        let inside = legacy.join("Old.kt");
        std::fs::write(&inside, "val omega = 1\n").unwrap();
        old(&inside);
        let cache = dir.join("cache");
        let mut all = files.clone();
        all.push(inside.clone());
        let first = WordIndex::new(Some(cache.clone()), Arc::new(|| false));
        first.open(&dir, all);
        wait(&first, |p| *p == Progress::Ready);
        drop(first);
        // closed: the folder goes; the other files are as they were
        std::fs::remove_dir_all(&legacy).unwrap();
        let again = WordIndex::new(Some(cache.clone()), Arc::new(|| false))
            .with_save_after(Duration::from_millis(100));
        again.open(&dir, files);
        wait(&again, |p| *p == Progress::Ready);
        let read = again.lock().read;
        let t = Instant::now();
        let back = loop {
            let copy = saved_of(&cache, &dir).into_iter().next().and_then(|f| load(&f));
            if let Some((_, _, back)) = copy
                && !back.by_path.contains_key(&inside)
            {
                break back;
            }
            assert!(t.elapsed() < Duration::from_secs(10), "the copy still has the deleted file");
            std::thread::sleep(Duration::from_millis(10));
        };
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read, 0, "nothing was read again");
        assert_eq!(back.len(), 2);
    }

    #[test]
    fn a_file_that_changes_between_the_worker_stat_and_its_read_is_not_trusted() {
        // r9 #7: the worker's own read path
        let dir = std::env::temp_dir().join(format!("dl-words-gap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("A.kt");
        std::fs::write(&p, "val a = 1\n").unwrap();
        old(&p);
        let (_, quiet, _) = read_trusted(&p, &|| {}).unwrap();
        let (_, raced, text) =
            read_trusted(&p, &|| std::fs::write(&p, "val a = 123456\n").unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(quiet, "an old, quiet file is trusted");
        assert!(!raced, "one rewritten in the gap is not");
        assert!(text.contains("123456"), "its words are those it was read with");
    }

    #[cfg(unix)]
    #[test]
    fn the_disk_stamp_of_a_file_with_an_old_mtime_and_a_new_ctime_is_not_trusted() {
        // r9 #7: the production entry point, at the real time
        let dir = std::env::temp_dir().join(format!("dl-words-ctime-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("A.kt");
        std::fs::write(&p, "val a = 1\n").unwrap();
        old(&p);
        // the clock is a second past the file's own change time, whatever the machine is doing
        let ctime = ctime_of(&crate::project::stamp(&std::fs::metadata(&p).unwrap())).unwrap();
        TEST_NOW.set(Some(ctime + Duration::from_secs(1)));
        let (_, trusted) = disk_stamp(&p).unwrap();
        TEST_NOW.set(None);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!trusted, "setting the mtime back does not set the ctime back");
    }

    #[test]
    fn a_copy_that_would_decode_past_a_fixed_memory_budget_is_not_restored() {
        // r10 #2, r11 #1: each kind of memory is charged, by hand-written numbers (not the loader's)
        let dir = std::env::temp_dir().join(format!("dl-words-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("x.words");
        let load_with = |bytes: &[u8], budget: u64, expect: Option<&Path>| {
            std::fs::write(&file, bytes).unwrap();
            load_budgeted(&file, u64::MAX, budget, expect).is_some()
        };
        let long = "d".repeat(100);
        let (p0, p1) = (format!("/p/a{long}"), format!("/p/b{long}"));
        let names = ["alpha", "beta", "gamma"];
        let bytes = crafted_files(&names, &[(&p0, 3, &[0, 1, 1]), (&p1, 1, &[2])]);
        // the bytes, the root and the commit, each word three times with 64 over, each path four
        // times with 200 over, each id eight bytes
        let words: u64 = names.iter().map(|n| n.len() as u64 * 3 + 64).sum();
        let paths: u64 = [&p0, &p1].iter().map(|p| p.len() as u64 * 4 + 200).sum();
        let want = bytes.len() as u64 + "/p".len() as u64 + "abc".len() as u64 + words + paths + 4 * 8;
        let at_want = load_with(&bytes, want, None);
        let one_less = load_with(&bytes, want - 1, None);
        // a root of 1 MiB with no record at all, and another project's copy
        let big_root = format!("/{}", "r".repeat(1 << 20));
        let mut header = Vec::new();
        header.extend_from_slice(MAGIC);
        put_u32(&mut header, FORMAT);
        put_str(&mut header, &big_root);
        put_str(&mut header, "abc");
        put_u32(&mut header, 0);
        put_u32(&mut header, 0);
        header.extend_from_slice(&[0; 8]);
        reseal(&mut header);
        let results = (
            at_want,
            one_less,
            load_with(&header, 64 << 20, None),
            load_with(&bytes, 64 << 20, Some(Path::new("/other"))),
            load_with(&bytes, 64 << 20, Some(Path::new("/p"))),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            results,
            (true, false, false, false, true),
            "exact at {want}; a 1 MiB root; another project's copy"
        );
    }

    #[test]
    fn a_stamp_that_differs_only_in_ctime_is_not_the_same_file() {
        // r11 #6: explicit stamps for the same-size rewrite that keeps size, inode and mtime
        let t = UNIX_EPOCH + Duration::new(1_700_000_000, 0);
        let mut w = Words::default();
        w.set(Path::new("/p/A.kt"), Some((10, Some(t), [5, 100, 0])), true, "alpha");
        let ids = w.ids_of(&["alpha".to_string(), "beta".to_string()]);
        let same = (10, Some(t), [5, 100, 0]);
        let ctime_moved = (10, Some(t), [5, 101, 0]);
        assert_eq!(w.spells(Path::new("/p/A.kt"), &same, &ids), Some(true));
        assert_eq!(w.spells(Path::new("/p/A.kt"), &ctime_moved, &ids), None);
    }

    #[test]
    fn the_worker_puts_in_no_more_than_64_files_at_once() {
        // r11 #6: 300 files, so a larger chunk would show
        let (dir, files) = old_files("chunk64", 300);
        let w = WordIndex::new(None, Arc::new(|| false));
        w.open(&dir, files);
        wait(&w, |p| *p == Progress::Ready);
        let most = w.shared.max_batch.load(Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(most, 64);
    }

    #[test]
    fn a_save_compacts_its_copy_and_leaves_the_live_index_alone_and_sizes_it_once() {
        // r11 #4: the lock is held for the copy of the shared words, nothing more
        let dir = std::env::temp_dir().join(format!("dl-words-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = Path::new("/p");
        let shared = Shared::default();
        let project = shared.begin(Some(Progress::Ready));
        {
            let mut i = shared.lock();
            let gone: String = (0..40).map(|k| format!("gone{k} ")).collect();
            i.words.set(Path::new("/p/A.kt"), None, true, &gone);
            i.words.set(Path::new("/p/A.kt"), None, true, "kept0 kept1 kept2");
        }
        SIZE_WALKS.with(|n| n.set(0));
        save_copy(Some(&dir), root, &shared, project);
        let walks = SIZE_WALKS.with(|n| n.get());
        let live = shared.lock().words.names.len();
        let (_, _, back) = load(&cache_file(&dir, root, "")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(back.names.len(), 3, "the copy has no dead word");
        assert_eq!(live, 43, "the live index was not remapped under the lock");
        assert_eq!(walks, 1, "the size is worked out once");
    }

    #[test]
    fn a_paused_restore_applies_deletions_and_new_files_in_order() {
        // r11 #3: legacy/ is deleted and legacy/New.kt made while the reopen waits for memory
        let (dir, files) = old_files("paused-order", 2);
        let legacy = dir.join("legacy");
        std::fs::create_dir_all(&legacy).unwrap();
        let old_file = legacy.join("Old.kt");
        std::fs::write(&old_file, "val oldwordx = 1\n").unwrap();
        old(&old_file);
        let mut all = files.clone();
        all.push(old_file.clone());
        let cache = dir.join("cache");
        let first = WordIndex::new(Some(cache.clone()), Arc::new(|| false));
        first.open(&dir, all.clone());
        wait(&first, |p| *p == Progress::Ready);
        drop(first);
        let critical = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let c = critical.clone();
        let w = WordIndex::new(Some(cache), Arc::new(move || c.load(Ordering::SeqCst)));
        w.open(&dir, all);
        wait(&w, |p| matches!(p, Progress::Paused { .. }));
        // Old.kt is reported changed, then its folder is deleted, then New.kt is made in it
        w.changed(vec![old_file.clone()]);
        std::fs::remove_dir_all(&legacy).unwrap();
        w.gone_under(vec![legacy.clone()]);
        std::fs::create_dir_all(&legacy).unwrap();
        let new_file = legacy.join("New.kt");
        std::fs::write(&new_file, "val newwordx = 1\n").unwrap();
        old(&new_file);
        w.changed(vec![new_file.clone()]);
        w.changed(vec![new_file.clone()]);
        // every report above is applied before memory clears
        w.barrier();
        critical.store(false, Ordering::SeqCst);
        wait(&w, |p| *p == Progress::Ready);
        let read = w.lock().read;
        let (new_in, old_in) = (files_of(&w, "newwordx").len(), files_of(&w, "oldwordx").len());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!((new_in, old_in), (1, 0), "the new file, not the deleted one");
        assert_eq!(read, 1, "only the new file was read");
    }

    #[test]
    fn a_saved_copy_skipped_under_critical_memory_is_restored_when_it_clears() {
        // r10 #6: the reopen reads no file when the stamps match, only later
        let (dir, files) = old_files("retry-restore", 2);
        let cache = dir.join("cache");
        let first = WordIndex::new(Some(cache.clone()), Arc::new(|| false));
        first.open(&dir, files.clone());
        wait(&first, |p| *p == Progress::Ready);
        drop(first);
        let critical = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let c = critical.clone();
        let w = WordIndex::new(Some(cache), Arc::new(move || c.load(Ordering::SeqCst)));
        w.open(&dir, files);
        wait(&w, |p| matches!(p, Progress::Paused { .. }));
        critical.store(false, Ordering::SeqCst);
        wait(&w, |p| *p == Progress::Ready);
        let read = w.lock().read;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read, 0, "the copy was read, not the files");
    }

    #[test]
    fn the_index_thread_does_not_trust_a_file_changed_between_its_stat_and_its_read() {
        // r10 #5: through the live worker
        let (dir, files) = old_files("live-gap", 2);
        let first = files[0].clone();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = calls.clone();
        let w = WordIndex::new(None, Arc::new(|| false)).with_gap(Arc::new(move || {
            if c.fetch_add(1, Ordering::SeqCst) == 0 {
                std::fs::write(&first, "val rewritten = 123456789\n").unwrap();
            }
        }));
        w.open(&dir, files.clone());
        wait(&w, |p| *p == Progress::Ready);
        let (raced, quiet) = {
            let mut i = w.lock();
            let words = i.words();
            (words.stamp(&files[0]).map(|s| s.1), words.stamp(&files[1]).map(|s| s.1))
        };
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(raced, Some(false), "the one rewritten in the gap");
        assert_eq!(quiet, Some(true), "the other");
    }

    #[test]
    fn a_copy_the_saver_writes_is_one_the_loader_admits_at_exactly_its_cost() {
        // r12 #2, #3: one estimator for both
        let mut w = Words::default();
        w.set(Path::new("/p/A.kt"), Some((5, None, [1, 2, 3])), true, "alpha beta gamma");
        w.set(Path::new("/p/Bb.kt"), None, true, "gamma delta");
        let snap = w.snapshot();
        let bytes = snap.encode(Path::new("/p"), "abc");
        let cost = snap.decoded_cost(Path::new("/p"), "abc", bytes.len());
        let dir = std::env::temp_dir().join(format!("dl-words-cost-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("x.words");
        std::fs::write(&file, &bytes).unwrap();
        let at = load_budgeted(&file, u64::MAX, cost, None).is_some();
        let below = load_budgeted(&file, u64::MAX, cost - 1, None).is_some();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(at && !below, "the loader's charge is the saver's: {cost}");
    }

    #[test]
    fn a_path_is_charged_before_it_is_made() {
        // r12 #2: a path past the budget is refused without a `PathBuf` of it
        let dir = std::env::temp_dir().join(format!("dl-words-charge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("x.words");
        let long = format!("/p/{}", "d".repeat(1 << 20));
        let bytes = crafted_files(&["a"], &[(&long, 0, &[])]);
        std::fs::write(&file, &bytes).unwrap();
        PATH_ALLOCS.with(|n| n.set(0));
        let refused = load_budgeted(&file, u64::MAX, 2 << 20, None).is_none();
        let made = PATH_ALLOCS.with(|n| n.get());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(refused);
        assert_eq!(made, 0, "no path was made");
    }

    #[test]
    fn a_save_that_the_loader_would_refuse_leaves_the_previous_copy_and_its_siblings() {
        // r12 #3
        let dir = std::env::temp_dir().join(format!("dl-words-refuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = Path::new("/p");
        let shared = Shared::default();
        let project = shared.begin(Some(Progress::Ready));
        shared.lock().words.set(Path::new("/p/A.kt"), None, true, "alpha beta");
        save_copy_within(Some(&dir), root, &shared, project, u64::MAX, u64::MAX);
        let file = cache_file(&dir, root, "");
        let kept = std::fs::read(&file).unwrap();
        let (_, _, back) = load(&file).unwrap();
        let snap = back.snapshot();
        let first_cost = snap.decoded_cost(root, "", kept.len());
        let sibling = dir.join(format!("{}-fff.words", project_key(root)));
        std::fs::write(&sibling, b"a sibling copy").unwrap();
        // the words grow: the copy fits the encoded limit but not what it costs to read back
        let many: String = (0..300).map(|k| format!("word{k} ")).collect();
        shared.lock().words.set(Path::new("/p/B.kt"), None, true, &many);
        save_copy_within(Some(&dir), root, &shared, project, u64::MAX, first_cost);
        let now = std::fs::read(&file).unwrap();
        let sib = std::fs::read(&sibling).unwrap();
        let reopened = load(&file).is_some();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(now, kept, "the previous copy, byte for byte");
        assert_eq!(sib, b"a sibling copy");
        assert!(reopened, "and it still loads");
    }

    #[test]
    fn a_save_compacts_its_copy_while_the_words_lock_is_free() {
        // r12 #7: compaction is outside the lock, whatever it is called from
        let dir = std::env::temp_dir().join(format!("dl-words-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shared = Arc::new(Shared::default());
        let project = shared.begin(Some(Progress::Ready));
        {
            let mut i = shared.lock();
            let gone: String = (0..40).map(|k| format!("gone{k} ")).collect();
            i.words.set(Path::new("/p/A.kt"), None, true, &gone);
            i.words.set(Path::new("/p/A.kt"), None, true, "kept0 kept1 kept2");
        }
        let free = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (s2, f2) = (shared.clone(), free.clone());
        IN_COMPACT.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                f2.store(s2.inner.try_lock().is_ok(), Ordering::SeqCst);
            }))
        });
        save_copy(Some(&dir), Path::new("/p"), &shared, project);
        IN_COMPACT.with(|h| *h.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(free.load(Ordering::SeqCst), "the lock was free while the copy was compacted");
    }

    #[test]
    fn many_ids_with_no_overlap_or_only_a_late_match_use_a_linear_merge() {
        // r12 #4, r16 #7: 600 asked-for ids no file shares but for the last one, 400 files of
        // 100 other words each; operations counted, not timed
        let mut w = Words::default();
        let st: Stamp = (1, None, [0; 3]);
        let spellings: Vec<String> = (0..600).map(|k| format!("name{k}")).collect();
        // the asked-for names take the lowest ids; every file's own words come after them
        w.set(Path::new("/p/Names.kt"), Some(st), true, &spellings.join(" "));
        let ids = w.ids_of(&spellings);
        assert_eq!(ids.len(), 600);
        let late = w.names[*ids.last().unwrap() as usize].to_string();
        for k in 0..400 {
            let mut text: String = (0..100).map(|j| format!("other{k}x{j} ")).collect();
            if k % 2 == 0 {
                text.push_str(&late);
            }
            w.set(Path::new(&format!("/p/F{k}.kt")), Some(st), true, &text);
        }
        SHARE_STEPS.with(|n| n.set(0));
        let mut hits = 0;
        let mut misses = 0;
        for k in 0..400 {
            match w.spells(Path::new(&format!("/p/F{k}.kt")), &st, &ids) {
                Some(true) => hits += 1,
                Some(false) => misses += 1,
                None => {}
            }
        }
        let steps = SHARE_STEPS.with(|n| n.get());
        assert_eq!((hits, misses), (200, 200), "the late match is found, no false one");
        // one pass over both per file: at most words + ids steps, far under a search per id
        assert!(steps <= 400 * (101 + 600), "{steps} steps");
    }

    #[test]
    fn two_dictionaries_never_share_a_version_even_when_equally_big() {
        // r13 #5: a restored copy replaces the words with another dictionary
        let (mut a, mut b) = (Words::default(), Words::default());
        a.set(Path::new("/p/A.kt"), None, true, "alpha beta");
        b.set(Path::new("/p/A.kt"), None, true, "beta alpha");
        assert_ne!(a.version(), b.version());
        assert_ne!(Words::default().version(), Words::default().version());
    }

    #[test]
    fn a_first_build_and_a_later_change_wait_for_memory_before_saving() {
        // r14 #3, r15 #5: memory is critical when the files have been read, first and after an
        // edit; each copy comes when it clears, with what was read
        let (dir, files) = old_files("save-critical", 2);
        let cache = dir.join("cache");
        let critical = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (c, c2) = (critical.clone(), critical.clone());
        let w = WordIndex::new(Some(cache.clone()), Arc::new(move || c.load(Ordering::SeqCst)))
            .with_save_after(Duration::from_millis(100))
            .with_gap(Arc::new(move || c2.store(true, Ordering::SeqCst)));
        let newest = || {
            let f = saved_of(&cache, &dir).into_iter().next()?;
            Some(load(&f)?.2)
        };
        let until = |what: &str, done: &dyn Fn() -> bool| {
            let t = Instant::now();
            while !done() {
                assert!(t.elapsed() < Duration::from_secs(20), "{what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        w.open(&dir, files.clone());
        wait(&w, |p| *p == Progress::Ready);
        until("the first save was not put off", &|| w.shared.deferred.load(Ordering::SeqCst) >= 1);
        assert!(saved_of(&cache, &dir).is_empty(), "a copy was written under critical memory");
        critical.store(false, Ordering::SeqCst);
        until("no copy after memory cleared", &|| newest().is_some());
        // an edit, read under critical memory again: its copy waits too
        std::fs::write(&files[0], "val freshword = 1\n").unwrap();
        old(&files[0]);
        w.changed(vec![files[0].clone()]);
        until("the delayed save was not put off", &|| w.shared.deferred.load(Ordering::SeqCst) >= 2);
        let during = newest().map(|n| n.files_with("freshword").count());
        critical.store(false, Ordering::SeqCst);
        until("the edit never reached a copy", &|| {
            newest().is_some_and(|n| n.files_with("freshword").count() == 1)
        });
        let after = newest().unwrap();
        let old_word = after.files_with("alpha0").count();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(during, Some(0), "the copy under pressure was the old one");
        assert_eq!(old_word, 0, "and the new one has not the word the edit removed");
    }

    #[test]
    fn files_known_to_be_gone_leave_the_index_by_path_without_a_walk() {
        // r14 #5
        let (dir, files) = old_files("gone-files", 40);
        let w = WordIndex::new(None, Arc::new(|| false));
        w.open(&dir, files.clone());
        wait(&w, |p| *p == Progress::Ready);
        let before = w.shared.full_walks.load(Ordering::SeqCst);
        for f in &files[..30] {
            w.gone_files(vec![f.clone()]);
        }
        w.barrier();
        let walks = w.shared.full_walks.load(Ordering::SeqCst) - before;
        let left = w.lock().words().len();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(left, 10, "30 of 40 went");
        assert_eq!(walks, 0, "none by a walk of the whole index");
    }

    #[cfg(unix)]
    #[test]
    fn reopening_the_oldest_copy_changes_who_is_evicted_and_writes_nothing() {
        // r15 #6: copies of A, B and C; A is reopened (checked out again); D is saved
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("dl-words-reuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (root, cache) = (dir.join("proj"), dir.join("cache"));
        std::fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&root)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        let shared = Shared::default();
        let project = shared.begin(Some(Progress::Ready));
        let long_ago = SystemTime::now() - Duration::from_secs(3600);
        let mut heads = Vec::new();
        for k in 0..3 {
            git(&["commit", "-q", "--allow-empty", "-m", &format!("c{k}")]);
            heads.push(crate::git::head_sha(&root).unwrap());
            save_copy(Some(&cache), &root, &shared, project);
            std::fs::File::options()
                .write(true)
                .open(cache_file(&cache, &root, &heads[k]))
                .unwrap()
                .set_modified(long_ago + Duration::from_secs(60 * k as u64))
                .unwrap();
        }
        // the oldest commit is open again: its copy is read and touched, not written
        git(&["checkout", "-q", &heads[0]]);
        let a = cache_file(&cache, &root, &heads[0]);
        let (inode, bytes) = (std::fs::metadata(&a).unwrap().ino(), std::fs::read(&a).unwrap());
        let loaded = load_copy(&cache, &root, &[]);
        let after = std::fs::metadata(&a).unwrap();
        // and a new commit saves its own
        git(&["commit", "-q", "--allow-empty", "-m", "d"]);
        let d = crate::git::head_sha(&root).unwrap();
        save_copy(Some(&cache), &root, &shared, project);
        let (a_left, b_left, c_left, d_left) = (
            a.exists(),
            cache_file(&cache, &root, &heads[1]).exists(),
            cache_file(&cache, &root, &heads[2]).exists(),
            cache_file(&cache, &root, &d).exists(),
        );
        let same = std::fs::read(&a).ok() == Some(bytes);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(loaded.is_some());
        assert_eq!(after.ino(), inode, "the copy was not written again");
        assert!(same, "and not changed");
        assert_eq!((a_left, b_left, c_left, d_left), (true, false, true, true), "B went, not A");
    }

    #[test]
    fn an_exact_deletion_cancels_the_pending_read_and_the_paused_restore_path() {
        // r15 #3
        let (dir, files) = old_files("gone-pending", 2);
        let cache = dir.join("cache");
        let first = WordIndex::new(Some(cache.clone()), Arc::new(|| false));
        first.open(&dir, files.clone());
        wait(&first, |p| *p == Progress::Ready);
        drop(first);
        let critical = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let c = critical.clone();
        let w = WordIndex::new(Some(cache), Arc::new(move || c.load(Ordering::SeqCst)));
        w.open(&dir, files.clone());
        wait(&w, |p| matches!(p, Progress::Paused { .. }));
        // both files are deleted while it waits; one is made again
        std::fs::remove_file(&files[0]).unwrap();
        std::fs::remove_file(&files[1]).unwrap();
        w.gone_files(vec![files[0].clone(), files[1].clone()]);
        std::fs::write(&files[1], "val back = 1\n").unwrap();
        old(&files[1]);
        w.changed(vec![files[1].clone()]);
        w.barrier();
        critical.store(false, Ordering::SeqCst);
        let t = Instant::now();
        while files_of(&w, "back").is_empty() {
            assert!(t.elapsed() < Duration::from_secs(20), "the file made again was never read");
            std::thread::sleep(Duration::from_millis(5));
        }
        w.barrier();
        let read = w.lock().read;
        let (back, gone) = (files_of(&w, "back").len(), files_of(&w, "alpha0").len());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read, 1, "only the file made again was read");
        assert_eq!((back, gone), (1, 0));
    }

    #[test]
    fn an_exact_deletion_ends_the_wait_for_the_last_pending_file() {
        // r15 #3: the only file still to be read is deleted while the worker waits for memory
        let (dir, files) = old_files("gone-last", 1);
        let w = WordIndex::new(None, Arc::new(|| true));
        w.open(&dir, files.clone());
        wait(&w, |p| matches!(p, Progress::Paused { done: 0, total: 1 }));
        std::fs::remove_file(&files[0]).unwrap();
        w.gone_files(files.clone());
        wait(&w, |p| *p == Progress::Ready);
        let read = w.lock().read;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read, 0, "nothing was read");
    }
}
