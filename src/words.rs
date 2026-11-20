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
    let trusted = st.1.is_some_and(|t| t + RACY <= now);
    Some((st, trusted))
}

/// The coarsest file time a disk may keep (FAT's two seconds).
const RACY: Duration = Duration::from_secs(2);

/// The wall clock ([`TEST_NOW`] in tests that set it).
fn now() -> SystemTime {
    #[cfg(test)]
    if let Some(t) = TEST_NOW.get() {
        return t;
    }
    SystemTime::now()
}

#[cfg(test)]
thread_local! {
    /// What [`now`] says on this thread.
    pub static TEST_NOW: std::cell::Cell<Option<SystemTime>> = const { std::cell::Cell::new(None) };
}

/// The words of each indexed file.
#[derive(Default)]
pub struct Words {
    ids: HashMap<Box<str>, u32>,
    /// Each word by id (for saving).
    names: Vec<Box<str>>,
    /// Each word's files by id, sorted.
    postings: Vec<Vec<u32>>,
    /// Each file by id; a removed file leaves `None` until its id is taken again.
    files: Vec<Option<FileWords>>,
    by_path: HashMap<PathBuf, u32>,
    free: Vec<u32>,
}

struct FileWords {
    path: PathBuf,
    /// Size and times when it was read; `None` for a text that was not read from disk.
    stamp: Option<Stamp>,
    /// The stamp can tell a later change (the file was not modified just before it was read).
    trusted: bool,
    words: Box<[u32]>,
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
    words_of(name).into_iter().eq([name])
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
        let mut ids: Vec<u32> = words.iter().map(|w| self.intern(w)).collect();
        ids.sort_unstable();
        self.put(path, stamp, trusted, ids.into());
    }

    /// The ids of `names` that some file spells (a name never seen is in no file). For
    /// [`Words::spells`]: the names must each be one plain word ([`is_word`]).
    pub fn ids_of(&self, names: &[String]) -> Vec<u32> {
        names
            .iter()
            .filter_map(|n| self.ids.get(n.as_str()).copied())
            .collect()
    }

    fn intern(&mut self, w: &str) -> u32 {
        if let Some(&id) = self.ids.get(w) {
            return id;
        }
        let id = self.names.len() as u32;
        self.names.push(w.into());
        self.postings.push(Vec::new());
        self.ids.insert(w.into(), id);
        id
    }

    fn put(&mut self, path: &Path, stamp: Option<Stamp>, trusted: bool, words: Box<[u32]>) {
        self.remove(path);
        let id = self.free.pop().unwrap_or(self.files.len() as u32);
        for &w in words.iter() {
            let p = &mut self.postings[w as usize];
            if let Err(at) = p.binary_search(&id) {
                p.insert(at, id);
            }
        }
        let entry = FileWords {
            path: path.to_path_buf(),
            stamp,
            trusted,
            words,
        };
        match self.files.get_mut(id as usize) {
            Some(slot) => *slot = Some(entry),
            None => self.files.push(Some(entry)),
        }
        self.by_path.insert(path.to_path_buf(), id);
    }

    /// Takes `path` out.
    pub fn remove(&mut self, path: &Path) {
        let Some(id) = self.by_path.remove(path) else {
            return;
        };
        if let Some(f) = self.files[id as usize].take() {
            for &w in f.words.iter() {
                let p = &mut self.postings[w as usize];
                if let Ok(at) = p.binary_search(&id) {
                    p.remove(at);
                }
            }
        }
        self.free.push(id);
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
        Some(ids.iter().any(|id| f.words.binary_search(id).is_ok()))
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
        self.ids
            .get(word)
            .map(|&w| self.postings[w as usize].as_slice())
            .unwrap_or_default()
            .iter()
            .filter_map(|&f| self.files[f as usize].as_ref().map(|f| f.path.as_path()))
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.by_path.len()
    }

    /// About how many bytes the index holds on the heap.
    pub fn heap_bytes(&self) -> usize {
        use std::mem::size_of;
        let words: usize = self.names.iter().map(|n| n.len()).sum();
        let postings: usize = self.postings.iter().map(|p| p.capacity() * 4).sum();
        let files: usize = self
            .files
            .iter()
            .flatten()
            .map(|f| f.words.len() * 4 + f.path.as_os_str().len() * 2)
            .sum();
        // the words twice (by id and in the map), map slots, posting and file headers
        words * 2
            + postings
            + files
            + self.ids.capacity() * (size_of::<Box<str>>() + 8)
            + self.postings.capacity() * size_of::<Vec<u32>>()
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
    Close,
}

/// The word index of the open project, built and kept up to date by its own thread: files are
/// read in chunks; a saved copy for the project (and its commit) is read first and only files
/// whose stamp moved are read again; changed files come through [`WordIndex::changed`]. Until a
/// file is in, a search reads it ([`Words::spells`] says `None`), so a search is never wrong,
/// only slower. While mac-guard says memory is critical, reading waits.
pub struct WordIndex {
    shared: Arc<Mutex<Inner>>,
    tx: Mutex<Option<Sender<Msg>>>,
    /// Says whether memory is critical now (mac-guard's status; tests set their own).
    critical: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Where saved copies go; `None` saves nothing.
    dir: Option<PathBuf>,
}

#[derive(Default)]
pub struct Inner {
    words: Words,
    /// Files read from disk so far (tests count them).
    #[cfg(test)]
    pub read: usize,
    progress: Option<Progress>,
    /// Counts opened projects: a chunk read for an older one is dropped.
    project: u64,
}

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

impl Default for WordIndex {
    fn default() -> Self {
        WordIndex::new(cache_dir(), Arc::new(memory_critical))
    }
}

/// Whether mac-guard says memory is critical now.
fn memory_critical() -> bool {
    crate::preview::room().contains("memory is critical")
}

impl WordIndex {
    pub fn new(dir: Option<PathBuf>, critical: Arc<dyn Fn() -> bool + Send + Sync>) -> WordIndex {
        WordIndex {
            shared: Arc::default(),
            tx: Mutex::new(None),
            critical,
            dir,
        }
    }

    fn send(&self, m: Msg) {
        let mut tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        if tx.is_none() {
            let (t, rx) = channel();
            let (shared, critical, dir) =
                (self.shared.clone(), self.critical.clone(), self.dir.clone());
            let spawned = std::thread::Builder::new()
                .name("droid-lite-words".into())
                .spawn(move || {
                    below_the_editor();
                    run(rx, shared, critical, dir)
                });
            if spawned.is_err() {
                eprintln!("droid-lite: could not start the word index; searches read every file");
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
        let (old, project) = {
            let mut i = self.lock();
            i.project += 1;
            i.progress = Some(Progress::Loading);
            (std::mem::take(&mut i.words), i.project)
        };
        drop(old); // freeing a big index does not hold the lock (the window takes it)
        self.send(Msg::Open {
            root: root.to_path_buf(),
            files,
            project,
        });
    }

    /// Drops the index (another project opens, or none).
    pub fn close(&self) {
        let old = {
            let mut i = self.lock();
            i.project += 1;
            i.progress = None;
            std::mem::take(&mut i.words)
        };
        drop(old);
        if self.tx.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            self.send(Msg::Close);
        }
    }

    /// Code files that changed on disk (a save, another editor, a branch checkout): read again.
    pub fn changed(&self, paths: Vec<PathBuf>) {
        if !paths.is_empty() && self.lock().progress.is_some() {
            self.send(Msg::Changed(paths));
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, Inner> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn progress(&self) -> Progress {
        self.lock().progress.clone().unwrap_or(Progress::Idle)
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

/// The word index thread: one project at a time; a newer message wins over the work at hand.
fn run(
    rx: Receiver<Msg>,
    shared: Arc<Mutex<Inner>>,
    critical: Arc<dyn Fn() -> bool + Send + Sync>,
    dir: Option<PathBuf>,
) {
    let lock = || shared.lock().unwrap_or_else(|e| e.into_inner());
    let mut next: Option<Msg> = None;
    let mut root: Option<PathBuf> = None;
    let mut todo: Vec<PathBuf> = Vec::new();
    let mut total = 0;
    let mut project = 0;
    let mut dirty = false;
    // the first reading of the project (changes later do not make it "not ready")
    let mut building = false;
    let mut checked = Instant::now() - MEMORY_CHECK;
    loop {
        let msg = match next.take() {
            Some(m) => Some(m),
            None if !todo.is_empty() => rx.try_recv().ok(),
            None if dirty => match rx.recv_timeout(SAVE_AFTER) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => {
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
                if lock().project != project {
                    continue; // a newer project is on its way
                }
                let kept = dir.as_deref().and_then(|d| load_copy(d, &r, &files));
                let mut i = lock();
                if i.project != project {
                    continue;
                }
                let (words, left) = kept.unwrap_or_else(|| (Words::default(), files));
                let old = std::mem::replace(&mut i.words, words);
                total = left.len();
                building = total > 0;
                i.progress = Some(if building {
                    Progress::Reading { done: 0, total }
                } else {
                    Progress::Ready
                });
                drop(i);
                drop(old);
                todo = left;
                todo.reverse(); // taken from the end: in file order
                root = Some(r);
                dirty = false;
                continue;
            }
            Some(Msg::Changed(paths)) => {
                if root.is_some() {
                    todo.splice(0..0, paths); // after the files already waiting
                    if building {
                        total = total.max(todo.len());
                    }
                }
                continue;
            }
            Some(Msg::Close) => {
                todo.clear();
                root = None;
                dirty = false;
                building = false;
                continue;
            }
            None => {}
        }
        if todo.is_empty() {
            continue;
        }
        // memory: wait while it is critical, answering messages meanwhile
        if checked.elapsed() >= MEMORY_CHECK {
            checked = Instant::now();
            if critical() {
                let done = total - todo.len().min(total);
                if building {
                    lock().progress = Some(Progress::Paused { done, total });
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
        // a chunk: read without the lock, put in under it
        let take = todo.len().min(CHUNK);
        let chunk: Vec<PathBuf> = todo.split_off(todo.len() - take);
        let read: Vec<ReadFile> = chunk
            .into_iter()
            .rev()
            .map(|p| {
                let got = disk_stamp(&p).and_then(|(st, trusted)| {
                    Some((st, trusted, std::fs::read_to_string(&p).ok()?))
                });
                (p, got)
            })
            .collect();
        // split into words before the lock: only the lookups and the lists are under it
        let split: Vec<Option<Vec<&str>>> = read
            .iter()
            .map(|(_, got)| {
                got.as_ref()
                    .map(|(_, _, text)| words_of(text).into_iter().collect())
            })
            .collect();
        let mut i = lock();
        if i.project != project {
            todo.clear();
            continue;
        }
        #[cfg(test)]
        {
            i.read += split.len();
        }
        for ((p, got), words) in read.iter().zip(&split) {
            match (got, words) {
                (Some((st, trusted, _)), Some(words)) => {
                    i.words.set_words(p, Some(*st), *trusted, words)
                }
                _ => i.words.remove(p),
            }
        }
        if building && !todo.is_empty() {
            let done = total - todo.len();
            i.progress = Some(Progress::Reading { done, total });
        }
        drop(i);
        dirty = true;
        if todo.is_empty() && building {
            building = false;
            total = 0;
            if let Some(r) = &root {
                save_copy(dir.as_deref(), r, &shared, project);
            }
            dirty = false;
            let mut i = lock();
            if i.project == project {
                i.progress = Some(Progress::Ready);
            }
        }
    }
}

/// The saved copy for `root` (its commit's, else the newest), with the files of `files` whose
/// stamp on disk is the saved one; the rest are returned to be read. Files that are no longer
/// in the project are dropped.
fn load_copy(dir: &Path, root: &Path, files: &[PathBuf]) -> Option<(Words, Vec<PathBuf>)> {
    let head = crate::git::head_sha(root).unwrap_or_default();
    let exact = cache_file(dir, root, &head);
    let candidates = std::iter::once(exact).chain(saved_of(dir, root));
    let (r, _, mut words) = candidates
        .filter_map(|f| load(&f))
        .find(|(r, _, _)| r == root)?;
    debug_assert_eq!(r, root);
    let mut left = Vec::new();
    let want: std::collections::HashSet<&Path> = files.iter().map(PathBuf::as_path).collect();
    let saved: Vec<PathBuf> = words.by_path.keys().cloned().collect();
    for p in saved {
        if !want.contains(p.as_path()) {
            words.remove(&p);
        }
    }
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
    Some((words, left))
}

/// Saves the index of `root` as its commit's copy (older copies past [`KEEP`] go).
fn save_copy(dir: Option<&Path>, root: &Path, shared: &Mutex<Inner>, project: u64) {
    let Some(dir) = dir else { return };
    let head = crate::git::head_sha(root).unwrap_or_default();
    let file = cache_file(dir, root, &head);
    // only the copy into memory holds the lock; the disk is written after it is let go
    let bytes = {
        let i = shared.lock().unwrap_or_else(|e| e.into_inner());
        if i.project != project {
            return;
        }
        encode(root, &head, &i.words)
    };
    if let Err(e) = write_file(&file, &bytes) {
        eprintln!("droid-lite: the word index was not saved: {e}");
        return;
    }
    for old in saved_of(dir, root).into_iter().skip(KEEP) {
        let _ = std::fs::remove_file(old);
    }
    prune(dir, SystemTime::now());
}

/// How long a saved copy of a project not opened since is kept.
const STALE: Duration = Duration::from_secs(30 * 24 * 3600);

/// Removes copies (of any project) not written for [`STALE`] and copies left half written by
/// a crash (`.tmp…` older than a day).
fn prune(dir: &Path, now: SystemTime) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let age = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok());
        let old = match name.rsplit_once('.') {
            Some((_, "words")) => age.is_some_and(|a| a > STALE),
            Some((_, ext)) if ext.starts_with("tmp") => {
                age.is_some_and(|a| a > Duration::from_secs(24 * 3600))
            }
            _ => false,
        };
        if old {
            let _ = std::fs::remove_file(e.path());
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
pub fn save(file: &Path, root: &Path, head: &str, words: &Words) -> std::io::Result<()> {
    write_file(file, &encode(root, head, words))
}

/// `words` of `root` at `head` as a saved index, ending in a checksum of the rest.
fn encode(root: &Path, head: &str, words: &Words) -> Vec<u8> {
    let mut out = Vec::with_capacity(words.heap_bytes() / 2);
    out.extend_from_slice(MAGIC);
    put_u32(&mut out, FORMAT);
    put_str(&mut out, &root.to_string_lossy());
    put_str(&mut out, head);
    put_u32(&mut out, words.names.len() as u32);
    for n in &words.names {
        put_str(&mut out, n);
    }
    let files: Vec<&FileWords> = words.files.iter().flatten().collect();
    put_u32(&mut out, files.len() as u32);
    for f in files {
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
pub fn load(file: &Path) -> Option<(PathBuf, String, Words)> {
    let mut bytes = Vec::new();
    std::fs::File::open(file)
        .ok()?
        .read_to_end(&mut bytes)
        .ok()?;
    let (body, sum) = bytes.split_at(bytes.len().checked_sub(8)?);
    if checksum(body) != u64::from_le_bytes(sum.try_into().ok()?) {
        return None;
    }
    let mut r = Reader { b: body, at: 0 };
    if r.take(8)? != MAGIC || r.u32()? != FORMAT {
        return None;
    }
    let root = PathBuf::from(r.str()?);
    let head = r.str()?.to_string();
    let mut w = Words::default();
    for _ in 0..r.u32()? {
        let n = r.str()?;
        w.intern(n);
    }
    for _ in 0..r.u32()? {
        let path = PathBuf::from(r.str()?);
        let stamp = match r.u8()? {
            1 => {
                let size = r.u64()?;
                let time = match r.u8()? {
                    1 => {
                        let secs = r.u64()?;
                        let nanos = r.u32()?;
                        Some(UNIX_EPOCH + Duration::new(secs, nanos))
                    }
                    _ => None,
                };
                let more = [r.u64()? as i64, r.u64()? as i64, r.u64()? as i64];
                Some((size, time, more))
            }
            _ => None,
        };
        let trusted = r.u8()? == 1;
        let n = r.u32()? as usize;
        // each id takes a byte at least: a count past the bytes left is no index
        let mut ids = Vec::with_capacity(n.min(r.b.len() - r.at));
        let mut last = 0u32;
        for _ in 0..n {
            last = last.checked_add(r.var()?)?;
            if last as usize >= w.names.len() {
                return None;
            }
            ids.push(last);
        }
        w.put(&path, stamp, trusted, ids.into());
    }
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
    fn var(&mut self) -> Option<u32> {
        let mut v = 0u32;
        for shift in (0..35).step_by(7) {
            let b = self.u8()?;
            v |= ((b & 0x7f) as u32).checked_shl(shift)?;
            if b & 0x80 == 0 {
                return Some(v);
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
        save(&file, Path::new("/p"), "abc", &w).unwrap();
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
        assert!(files_of(&w, "alpha").is_empty());
        assert_eq!(w.progress(), Progress::Idle);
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
        let w = WordIndex::new(Some(cache), Arc::new(|| false));
        w.open(&a, files_a);
        w.open(&b, files_b.clone());
        wait(&w, |p| *p == Progress::Ready);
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
        save(&file, Path::new("/p"), "abc", &w).unwrap();
        let mut bytes = std::fs::read(&file).unwrap();
        assert!(load(&file).is_some());
        // the last word id of the file: a flipped bit would drop or change a word
        let at = bytes.len() - 9;
        bytes[at] ^= 1;
        std::fs::write(&file, &bytes).unwrap();
        assert!(load(&file).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_save_leaves_no_half_written_copy_and_old_copies_go() {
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
            ("old.words", 40),
            ("new.words", 1),
            ("a.tmp9", 2),
            ("b.tmp9", 0),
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
        prune(&dir, now);
        assert_eq!(names(&dir), ["b.tmp9", "new.words"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
