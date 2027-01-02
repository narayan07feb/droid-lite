//! The one background worker for code insight: when a file is opened (or edited), what each of
//! its names means, where each of its declarations is used and its Hilt links are worked out
//! there, in short chunks under the index's read lock so the editor can keep updating the index.
//! One thread, started once; a newer request of the same kind cancels the older one; finished
//! results are kept per file and reused while neither the file nor anything it depends on
//! changed. A request someone waits for (Find in Files, a hover's usages) runs between the
//! chunks of a long file pass, on the same thread. A task that panics is logged and dropped;
//! the thread goes on.

use super::FoundLine;
use crate::accessors::Access;
use crate::index::{Hit, Shared};
use crate::resolve::{Cache, DeclRef, HiltGraph, Res, Resolver, Texts};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

/// The longest the worker held the index's read lock, in microseconds: an edit waits at most
/// that long to update the index.
pub(super) static LONGEST_LOCK: AtomicU64 = AtomicU64::new(0);

/// How long one chunk holds the index's read lock.
const CHUNK: Duration = Duration::from_millis(8);

/// How much of the file one step of the name pass reads.
const STEP: usize = 512;

/// How many files are read from disk at a time, before the lock is taken.
const AHEAD: usize = 16;

/// The kind of the open file's pass: it gives way to every other kind, which someone waits for.
const FILE: &str = "file";

/// A file's names and their uses.
pub(super) type Usages = HashMap<(Option<String>, String), Vec<Hit>>;

/// A file's code insight, for one version of its text.
#[derive(Clone, Default)]
pub(super) struct FileXref {
    pub path: PathBuf,
    pub rev: u64,
    /// What each name means: start, end and meaning, in file order.
    pub refs: Arc<Vec<(usize, usize, Res)>>,
    pub chains: Arc<HashMap<usize, crate::resolve::LibCall>>,
    /// Uses of each declaration of the file, by container and name.
    pub usages: Arc<Usages>,
    pub hilt: Vec<HiltLink>,
}

impl FileXref {
    /// The meaning of the name that covers byte `at`.
    pub fn at(&self, at: usize) -> Option<&Res> {
        let i = self.refs.partition_point(|r| r.1 < at);
        self.refs
            .get(i)
            .filter(|r| r.0 <= at && at <= r.1)
            .map(|r| &r.2)
    }
}

/// One Hilt link above a declaration.
#[derive(Clone, Debug)]
pub(super) struct HiltLink {
    /// Offset of the declaration (or parameter) the link belongs to.
    pub at: usize,
    /// "Injected in": the binding's injection sites; else the providers of a site.
    pub injected: bool,
    pub title: String,
    pub hits: Vec<Hit>,
}

type Task = Box<dyn FnOnce(&State, &dyn Fn() -> bool) + Send>;
type Queued = (&'static str, Task);

/// The index as a pass starts: its generation, the code files under the project and a digest
/// of the open file's own entry.
struct Snapshot {
    generation: u64,
    files: Arc<Vec<PathBuf>>,
    own: u64,
}

use crate::project::Stamp;
use crate::words::{WordIndex, disk_stamp as stamp, words_of};

/// What the worker keeps between tasks.
pub(super) struct State {
    index: Shared,
    graph: RefCell<HiltGraph>,
    /// Finished file results with what they depend on.
    done: RefCell<HashMap<PathBuf, Kept>>,
    /// Counts uses of kept results, so the least recently used one goes first.
    uses: Cell<u64>,
    /// The words each project file on disk spells, with its stamp then: an unchanged file that
    /// spells none of the names looked for is not read again.
    words: Arc<WordIndex>,
    ctx: Option<egui::Context>,
    /// How long one chunk may hold the index's read lock.
    budget: Duration,
    /// How many times the lock was taken.
    holds: Cell<u64>,
    /// Where tasks arrive, and the ones that arrived and wait.
    inbox: Option<Receiver<Queued>>,
    waiting: RefCell<VecDeque<Queued>>,
    /// The kinds of the tasks running now, outermost first: a waiting task of another kind
    /// runs between their chunks (one of a running kind waits: the running one is stale).
    running: RefCell<Vec<&'static str>>,
}

/// A file's names and usages (Hilt links are worked out again each time: the graph moves).
struct Kept {
    /// Hash of the text and the declarations it was worked out for (a reopened tab starts its
    /// version count again; declarations read from an older text sit at other offsets).
    hash: u64,
    /// The index generation it is known good at.
    generation: u64,
    /// What the index held for the file itself then ([`own_digest`]).
    own: u64,
    /// When it was last used ([`State::uses`]).
    used: u64,
    /// Files it read: where its names are declared, their types, their supertypes.
    deps: HashSet<PathBuf>,
    /// The file's declaration names: a changed file that spells one may use it.
    names: Vec<String>,
    /// Each name the file spells, found or not, with a digest of its declarations in the
    /// project: a changed file that adds one may change what the name means here.
    words: HashMap<String, u64>,
    refs: Arc<Vec<(usize, usize, Res)>>,
    chains: Arc<HashMap<usize, crate::resolve::LibCall>>,
    usages: Arc<Usages>,
}

impl State {
    fn new(index: Shared, ctx: Option<egui::Context>, words: Arc<WordIndex>) -> State {
        State {
            index,
            graph: RefCell::default(),
            done: RefCell::default(),
            uses: Cell::new(0),
            words,
            ctx,
            budget: CHUNK,
            holds: Cell::new(0),
            inbox: None,
            waiting: RefCell::default(),
            running: RefCell::default(),
        }
    }

    /// Runs `f` with a resolver under a short read lock. The disk is not read meanwhile: a file
    /// `f` wants that was not read ahead is noted ([`Texts::missed`]); what `f` worked out from
    /// then on is to be thrown away and worked out again after [`State::read_missed`].
    fn with<R>(&self, texts: &Texts, cache: &Cache, f: impl FnOnce(&Resolver) -> R) -> R {
        // the editor's queued changes go in first, under a short write lock
        self.index.flush();
        let t = Instant::now();
        let index = self.index.read();
        self.holds.set(self.holds.get() + 1);
        texts.set_locked(true);
        let r = Resolver::with(&index, texts, cache);
        let out = f(&r);
        texts.set_locked(false);
        drop(index);
        LONGEST_LOCK.fetch_max(t.elapsed().as_micros() as u64, Ordering::Relaxed);
        out
    }

    /// Reads the files missed under the lock, without it; the types worked out with a file
    /// missing are dropped.
    fn read_missed(&self, texts: &Texts, cache: &Cache) -> bool {
        let missed = texts.read_missed();
        if missed {
            cache.forget_types();
        }
        missed
    }

    /// [`State::with`] again until no file was missed.
    fn resolve<R>(&self, texts: &Texts, cache: &Cache, f: impl Fn(&Resolver) -> R) -> R {
        loop {
            let out = self.with(texts, cache, &f);
            if !self.read_missed(texts, cache) {
                return out;
            }
        }
    }

    /// The project's code files: what the index holds under `root`, sorted (worked out here,
    /// not on the editor's thread).
    pub(super) fn code_files(&self, root: &Path) -> Arc<Vec<PathBuf>> {
        self.snapshot(root, root).files
    }

    /// What a pass over `path` starts from, read under one lock: a file added later is newer
    /// than the generation, so a kept result sees it changed.
    fn snapshot(&self, root: &Path, path: &Path) -> Snapshot {
        self.index.flush();
        let index = self.index.read();
        Snapshot {
            generation: index.generation,
            files: Arc::new(index.files_under(root)),
            own: own_digest(&index, path),
        }
    }

    /// [`Shared::rescan`] on this thread.
    pub(super) fn rescan(&self) {
        self.index.rescan();
    }

    /// Drops what the worker kept of the old project (another one opens).
    fn forget(&self) {
        self.done.borrow_mut().clear();
        self.graph.replace(HiltGraph::default());
    }

    fn touch(&self) -> u64 {
        self.uses.set(self.uses.get() + 1);
        self.uses.get()
    }

    /// The next task: one someone waits for first, else the oldest; only the newest of each
    /// kind is kept. `block` waits for one; else `None` when none of those waits (one of a
    /// kind running now does not count).
    fn next(&self, block: bool) -> Option<Queued> {
        let inbox = self.inbox.as_ref()?;
        let mut waiting = self.waiting.borrow_mut();
        let add = |w: &mut VecDeque<Queued>, t: Queued| {
            w.retain(|(k, _)| *k != t.0);
            w.push_back(t);
        };
        while let Ok(t) = inbox.try_recv() {
            add(&mut waiting, t);
        }
        if waiting.is_empty() && block {
            add(&mut waiting, inbox.recv().ok()?);
        }
        let running = self.running.borrow();
        let at = match waiting
            .iter()
            .position(|(k, _)| *k != FILE && !running.contains(k))
        {
            Some(i) => i,
            None if block => 0,
            None => return None,
        };
        waiting.remove(at)
    }

    /// Runs the tasks someone waits for that arrived meanwhile (between two chunks of a long
    /// pass, or of a task run that way: each waiting kind gets its turn).
    fn serve_waiting(&self) {
        while let Some((kind, task)) = self.next(false) {
            run(self, kind, task);
        }
    }
}

/// Runs `step` under the index's read lock until it says it is done, as many steps as fit in
/// the time budget per hold (at least one), letting the lock go between holds; `None` when
/// cancelled. A step that missed a file ([`Texts::missed`]) keeps nothing and says it is not
/// done: it runs again once the file is read.
fn in_chunks(
    s: &State,
    texts: &Texts,
    cache: &Cache,
    stale: &dyn Fn() -> bool,
    mut step: impl FnMut(&Resolver) -> bool,
) -> Option<()> {
    let mut done = false;
    while !done {
        if stale() {
            return None;
        }
        let t = Instant::now();
        s.with(texts, cache, |r| {
            while !done {
                done = step(r);
                if t.elapsed() >= s.budget || texts.missed() {
                    break;
                }
            }
        });
        s.read_missed(texts, cache);
        s.serve_waiting();
        std::thread::yield_now();
    }
    Some(())
}

/// The uses of `decls` in `files`: each file is read once, from disk before the lock is taken,
/// and `hit` gets its text with each use (index into `decls`, offset, read or write for a
/// property). `None` when cancelled.
#[allow(clippy::too_many_arguments)]
fn uses_in_files(
    s: &State,
    texts: &Texts,
    cache: &Cache,
    stale: &dyn Fn() -> bool,
    files: &[PathBuf],
    decls: &[DeclRef],
    kdoc: bool,
    mut hit: impl FnMut(&Path, &str, usize, usize, Option<Access>),
) -> Option<()> {
    let spellings = s.resolve(texts, cache, |r| r.names_of(decls));
    let mut names: Vec<String> = spellings.iter().flatten().cloned().collect();
    // each spelling once: the word lookup and the text scan read each only once
    names.sort();
    names.dedup();
    // a name that is not one plain word (a backticked name) cannot be looked up: read every file
    let plain = names.iter().all(|n| crate::words::is_word(n));
    // words read for this project only: a project opened meanwhile has its own index
    let project = s.words.project();
    let (mut next, mut ready) = (0, VecDeque::new());
    // the ids of the names, for one version of the dictionary: looked up again only when it changes
    let mut ids: Option<((u64, u64), Vec<u32>)> = None;
    loop {
        if stale() {
            return None;
        }
        // without the lock: the next files that spell one of the names
        while ready.is_empty() && next < files.len() {
            let end = (next + AHEAD).min(files.len());
            // an open tab's text is its own (maybe unsaved): never the index's
            let stamps: Vec<Option<(Stamp, bool)>> = files[next..end]
                .iter()
                .map(|f| {
                    // (a name the index cannot look up needs no stamp: the files are read)
                    let st = (plain && !texts.open.contains_key(f)).then(|| stamp(f)).flatten();
                    #[cfg(test)]
                    STAT_HOOK.with(|h| {
                        if let Some(hook) = h.borrow().as_ref() {
                            hook(f);
                        }
                    });
                    st
                })
                .collect();
            // what the index knows of each file (`None`: not in, or changed since): the index
            // thread may hold the words (a chunk, a save), then these files are read
            let known: Vec<Option<bool>> = match s.words.try_lock().filter(|_| plain) {
                Some(mut i) => {
                    let w = i.words();
                    if ids.as_ref().map(|c| c.0) != Some(w.version()) {
                        ids = Some((w.version(), w.ids_of(&names)));
                    }
                    let ids = &ids.as_ref().expect("just set").1;
                    files[next..end]
                        .iter()
                        .zip(&stamps)
                        .map(|(f, st)| st.as_ref().and_then(|(st, _)| w.spells(f, st, ids)))
                        .collect()
                }
                None => vec![None; end - next],
            };
            for ((f, on_disk), known) in files[next..end].iter().zip(stamps).zip(known) {
                // a file the index says spells none of the names is skipped only if its stamp is
                // still the one it was judged by: it may have been rewritten since the batch's
                // first stat (an edit in the instant after this one is the limit, as for any search)
                if plain
                    && known == Some(false)
                    && on_disk
                        .as_ref()
                        .is_some_and(|(st, _)| stamp(f).is_some_and(|(now, _)| now == *st))
                {
                    continue;
                }
                // read now, after its stamp: a copy read ahead earlier may be older
                let Some(t) = texts.read_fresh(f) else {
                    continue;
                };
                // the words of the text, once: for the index and for the names asked
                let spelled = if plain { words_of(&t) } else { Default::default() };
                // put in only what the index lacks or holds from before
                if let Some((st, trusted)) = on_disk
                    && known.is_none()
                {
                    let all: Vec<&str> = spelled.iter().copied().collect();
                    keep_word_set(s, project, f, st, trusted, &all);
                }
                let uses = if plain {
                    names.iter().any(|n| spelled.contains(n.as_str()))
                } else {
                    names.iter().any(|n| t.contains(n.as_str()))
                };
                if uses {
                    ready.push_back((f, t));
                }
            }
            next = end;
            // a batch with no file to read is also a place to stop, or to let a queued request run
            if ready.is_empty() {
                if stale() {
                    return None;
                }
                s.serve_waiting();
                std::thread::yield_now();
            }
        }
        if ready.is_empty() {
            return Some(());
        }
        let t = Instant::now();
        s.with(texts, cache, |r| {
            while let Some((f, text)) = ready.pop_front() {
                let found = r.usages_with_access(decls, &spellings, f, &text, kdoc);
                if texts.missed() {
                    ready.push_front((f, text));
                    break;
                }
                for (ti, at, access) in found {
                    hit(f, &text, ti, at, access);
                }
                if t.elapsed() >= s.budget {
                    break;
                }
            }
        });
        s.read_missed(texts, cache);
        s.serve_waiting();
        std::thread::yield_now();
    }
}

#[cfg(test)]
type StatHook = Box<dyn Fn(&Path)>;

#[cfg(test)]
thread_local! {
    /// Runs after each file a search stats, with its path (tests rewrite a file between two stats).
    static STAT_HOOK: std::cell::RefCell<Option<StatHook>> = const { std::cell::RefCell::new(None) };
}

/// Puts the words of file `f` (read at stamp `st`) in the word index, when it is still for
/// `project` and the index thread does not hold it now (the next search reads the file again).
#[cfg(test)]
fn keep_words(s: &State, project: u64, f: &Path, st: Stamp, trusted: bool, text: &str) {
    let words: Vec<&str> = words_of(text).into_iter().collect();
    keep_word_set(s, project, f, st, trusted, &words);
}

/// [`keep_words`] with the words already split.
fn keep_word_set(s: &State, project: u64, f: &Path, st: Stamp, trusted: bool, words: &[&str]) {
    // a file that changed while it was read has words nobody can vouch for later
    let trusted = trusted && crate::words::unchanged_since(f, &st);
    if let Some(mut i) = s.words.try_lock()
        && s.words.project() == project
    {
        i.words().set_words(f, Some(st), trusted, words);
    }
}

/// Puts the calling thread below the editor's: its chunks never compete with a frame. Not
/// background priority, which also slows its disk reads a lot (hover and Find wait on them).
fn below_the_editor() {
    #[cfg(target_os = "macos")]
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
    #[cfg(target_os = "linux")]
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t, 10);
    }
}

/// The handle the editor keeps: sends tasks to the worker thread.
pub(super) struct Xref {
    tx: Sender<Queued>,
    /// The project's word index (the worker reads it; the window tells it what changed).
    pub words: Arc<WordIndex>,
    latest: HashMap<&'static str, Arc<AtomicU64>>,
    seq: u64,
    /// The newest file result, and where the next ones arrive.
    pub file: Option<FileXref>,
    file_rx: Option<Receiver<FileXref>>,
    /// (path, rev, index generation) last asked for.
    asked: Option<(PathBuf, u64, u64)>,
}

impl Xref {
    pub fn start(index: Shared, ctx: Option<egui::Context>) -> Xref {
        Xref::start_with(index, ctx, Arc::new(WordIndex::default()))
    }

    pub fn start_with(index: Shared, ctx: Option<egui::Context>, words: Arc<WordIndex>) -> Xref {
        let (tx, rx) = channel::<Queued>();
        let w = words.clone();
        let spawned = std::thread::Builder::new()
            .name("droid-lite-xref".into())
            // name resolution recurses through receivers and supertypes
            .stack_size(64 << 20)
            .spawn(move || {
                below_the_editor();
                let mut state = State::new(index, ctx, w);
                state.inbox = Some(rx);
                while let Some((kind, task)) = state.next(true) {
                    run(&state, kind, task);
                }
            });
        if spawned.is_err() {
            eprintln!("droid-lite: could not start the code insight worker");
        }
        Xref {
            tx,
            words,
            latest: HashMap::new(),
            seq: 0,
            file: None,
            file_rx: None,
            asked: None,
        }
    }

    /// Queues `f` as the newest task of `kind`; an older one of that kind stops at its next check.
    pub fn submit(
        &mut self,
        kind: &'static str,
        f: impl FnOnce(&State, &dyn Fn() -> bool) + Send + 'static,
    ) {
        self.seq += 1;
        let seq = self.seq;
        let latest = self.latest.entry(kind).or_default().clone();
        latest.store(seq, Ordering::SeqCst);
        let task: Task = Box::new(move |s, _| {
            let stale = || latest.load(Ordering::SeqCst) != seq;
            if !stale() {
                f(s, &stale);
            }
        });
        let _ = self.tx.send((kind, task));
    }

    /// Stops every queued or running task (another project opens): none of them answers, and
    /// what the worker kept of the old project is dropped.
    pub fn cancel_all(&mut self) {
        for latest in self.latest.values() {
            latest.store(0, Ordering::SeqCst);
        }
        self.file = None;
        self.file_rx = None;
        self.asked = None;
        self.submit("forget", |s, _| s.forget());
    }

    /// Takes a finished file result.
    pub fn poll(&mut self) -> bool {
        let Some(rx) = &self.file_rx else {
            return false;
        };
        let mut got = false;
        loop {
            match rx.try_recv() {
                Ok(r) => {
                    self.file = Some(r);
                    got = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                // cancelled or failed: asked again when the file or the index changes
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.file_rx = None;
                    break;
                }
            }
        }
        got
    }

    /// Whether the file's insight was already asked for at this text and index version.
    pub fn asked_for(&self, path: &Path, rev: u64, generation: u64) -> bool {
        self.asked
            .as_ref()
            .is_some_and(|(p, r, g)| p == path && *r == rev && *g == generation)
    }

    /// The newest result for this file at this text version.
    pub fn for_file(&self, path: &Path, rev: u64) -> Option<&FileXref> {
        self.file
            .as_ref()
            .filter(|f| f.path == path && f.rev == rev)
    }

    /// Asks for the file's insight when its text or the index changed since the last ask.
    #[allow(clippy::too_many_arguments)]
    pub fn want_file(
        &mut self,
        path: &Path,
        rev: u64,
        generation: u64,
        text: &str,
        open: HashMap<PathBuf, Arc<str>>,
        root: PathBuf,
        targets: Vec<((Option<String>, String), usize)>,
    ) {
        let key = (path.to_path_buf(), rev, generation);
        if self.asked.as_ref() == Some(&key) {
            return;
        }
        self.asked = Some(key);
        let (tx, rx) = channel();
        self.file_rx = Some(rx);
        let path = path.to_path_buf();
        let text: Arc<str> = Arc::from(text);
        self.submit(FILE, move |s, stale| {
            let snap = s.snapshot(&root, &path);
            if let Some(r) = file_pass(s, &path, rev, text, open, &snap, &root, &targets, stale) {
                let _ = tx.send(r);
                if let Some(c) = &s.ctx {
                    c.request_repaint();
                }
            }
        });
    }

    /// Finds the uses of `target` in the project's code files (under `root`) on the worker;
    /// `reply` gets them.
    pub fn find_usages(
        &mut self,
        kind: &'static str,
        target: DeclRef,
        open: HashMap<PathBuf, Arc<str>>,
        root: PathBuf,
        reply: impl FnOnce(Vec<FoundLine>) + Send + 'static,
    ) {
        self.find_usages_of(kind, vec![target], open, root, reply);
    }

    /// [`Xref::find_usages`] of several declarations one use may mean together (a Java getter and
    /// setter that `x.foo++` calls): a place that means more than one is listed once. A target may
    /// be a local name too: only a parameter, named at a call, has uses outside its file.
    pub fn find_usages_of(
        &mut self,
        kind: &'static str,
        targets: Vec<DeclRef>,
        open: HashMap<PathBuf, Arc<str>>,
        root: PathBuf,
        reply: impl FnOnce(Vec<FoundLine>) + Send + 'static,
    ) {
        self.submit(kind, move |s, stale| {
            let mut files = s.code_files(&root);
            let texts = Texts::new(open);
            let cache = Cache::default();
            if s.resolve(&texts, &cache, |r| targets.iter().all(|t| r.stays_in_file(t))) {
                let own = files.iter().filter(|f| targets.iter().any(|t| t.0 == **f));
                files = Arc::new(own.cloned().collect());
            }
            let mut found: Vec<super::FoundLine> = Vec::new();
            let mut seen = HashMap::new();
            let _ = uses_in_files(
                s,
                &texts,
                &cache,
                stale,
                &files,
                &targets,
                // the hover card counts code only, like the gutter
                kind == "find",
                |f, text, _, at, access| {
                    // a place that means both accessors is one, read and written
                    match seen.entry((f.to_path_buf(), at)) {
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert(found.len());
                            found.push(super::FoundLine {
                                access,
                                ..super::found_line(f, text, at)
                            });
                        }
                        std::collections::hash_map::Entry::Occupied(e) => {
                            let kept = &mut found[*e.get()];
                            if kept.access != access {
                                kept.access = Some(crate::accessors::Access::Both);
                            }
                        }
                    }
                },
            );
            // the declaration is listed too, like the plain search does (the hover card and the
            // usages dropdown leave it out)
            // (not in a file deleted on disk that is still open)
            for t in targets.iter().filter(|t| files.contains(&t.0)) {
                if let Some(text) = texts.read(&t.0) {
                    found.push(super::found_line(&t.0, &text, t.1));
                }
            }
            found.sort_by(|a, b| a.path.cmp(&b.path).then(a.offset.cmp(&b.offset)));
            if !stale() {
                reply(found);
                if let Some(c) = &s.ctx {
                    c.request_repaint();
                }
            }
        });
    }
}

impl Xref {
    /// Find usages of a library member (`LocationManager.requestLocationUpdates` called with that
    /// many arguments): the places the resolver reads as that same library call, never project
    /// declarations that share the name.
    pub fn find_lib_usages(
        &mut self,
        kind: &'static str,
        call: crate::resolve::LibCall,
        open: HashMap<PathBuf, Arc<str>>,
        root: PathBuf,
        reply: impl FnOnce(Vec<(FoundLine, crate::resolve::LibCall)>) + Send + 'static,
    ) {
        self.submit(kind, move |s, stale| {
            let files = s.code_files(&root);
            let texts = Texts::new(open);
            let cache = Cache::default();
            let same = |c: &crate::resolve::LibCall| may_be_same(c, &call);
            let mut found = Vec::new();
            for f in files.iter() {
                if stale() {
                    return;
                }
                let Some(text) = texts.read(f) else { continue };
                if !text.contains(call.member.as_str()) {
                    continue;
                }
                let at: Vec<(usize, crate::resolve::LibCall)> = s.resolve(&texts, &cache, |r| {
                    let Some(fi) = r.file(f) else {
                        return Vec::new();
                    };
                    crate::refactor::occurrences_in(f, &text, &call.member)
                        .iter()
                        .filter_map(|o| match r.resolve(&fi, o.start) {
                            Res::Lib(c) if same(&c) => Some((o.start, c)),
                            _ => None,
                        })
                        .collect()
                });
                found.extend(
                    at.into_iter()
                        .map(|(o, c)| (super::found_line(f, &text, o), c)),
                );
            }
            if !stale() {
                reply(found);
                if let Some(c) = &s.ctx {
                    c.request_repaint();
                }
            }
        });
    }
}

impl Xref {
    /// What the name at byte `at` of `path` means for Go to declaration or Find usages
    /// asked before the file's whole pass is done (open texts as they are now).
    pub fn resolve_one(
        &mut self,
        path: PathBuf,
        open: HashMap<PathBuf, Arc<str>>,
        at: usize,
        goto: bool,
        reply: impl FnOnce(Res) + Send + 'static,
    ) {
        self.submit("resolve-one", move |s, stale| {
            while goto && !s.index.flush() {
                if stale() { return }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let texts = Texts::new(open);
            let cache = Cache::default();
            // Go to declaration also follows a value a library call returned
            let res = s.resolve(&texts, &cache, |r| {
                r.file(&path).map(|fi| if goto { r.resolve_for_goto(&fi, at) } else { r.resolve(&fi, at) })
            });
            if !stale() {
                reply(res.unwrap_or(Res::None));
                if let Some(c) = &s.ctx {
                    c.request_repaint();
                }
            }
        });
    }
}

/// Two library calls may mean the same declaration: the same member, as many arguments, and where
/// both know an argument's type, types that can be the same parameter. Which class declares it is
/// checked after, by looking each up ([`super::libsrc_ui::exact_usages`]). A Kotlin library
/// function with default parameters called with fewer arguments is not matched (a known limit).
fn may_be_same(a: &crate::resolve::LibCall, b: &crate::resolve::LibCall) -> bool {
    let args = match (&a.args, &b.args) {
        (Some(x), Some(y)) => {
            // a Java caller widens numbers (`0` for a float): any two numbers may be one parameter
            let java = a.java || b.java;
            let number = |t: &[String]| {
                t.first().is_some_and(|n| {
                    matches!(
                        n.as_str(),
                        "Int" | "Long" | "Short" | "Byte" | "Float" | "Double"
                    )
                })
            };
            x.len() == y.len()
                && x.iter()
                    .zip(y)
                    .all(|(p, q)| crate::libsrc::same_type(p, q) || java && number(p) && number(q))
        }
        (None, None) => true,
        _ => false,
    };
    a.member == b.member && args
}

/// [`may_be_same`] and on the same class (by its qualified name when both know it): the check
/// when the declaration cannot be read.
pub(super) fn same_lib_call(a: &crate::resolve::LibCall, b: &crate::resolve::LibCall) -> bool {
    let class = match (&a.qualified, &b.qualified) {
        (Some(x), Some(y)) => x == y,
        _ => a.class == b.class,
    };
    class && may_be_same(a, b)
}

/// Runs one task; a panic is logged and the task dropped (its reply channel closes, so whoever
/// waits sees it ended), and the worker goes on with the next.
fn run(state: &State, kind: &'static str, task: Task) {
    state.running.borrow_mut().push(kind);
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task(state, &|| false)));
    state.running.borrow_mut().pop();
    if ran.is_err() {
        eprintln!("droid-lite: a code insight task ({kind}) failed; the worker goes on");
        // a pass cut short may have left the graph half taken
        state.graph.replace(HiltGraph::default());
    }
}

fn key_hash(text: &str, targets: &[((Option<String>, String), usize)]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (text, targets).hash(&mut h);
    h.finish()
}

/// A digest of what the index holds for `path`: its package and each declaration's name, place,
/// container and kind.
fn own_digest(index: &crate::index::Index, path: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    if let Some(f) = index.files.get(path) {
        f.package.hash(&mut h);
        for d in &f.decls {
            (&d.name, d.offset, &d.container, d.kind).hash(&mut h);
        }
    }
    h.finish()
}

/// A digest of the project's declarations named `name`: which files declare it, in which
/// package and container, of which kind and with which modifiers (`private`, `internal`), but
/// not where in the file, so an edit above them keeps it.
fn digest(index: &crate::index::Index, name: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    // with the declarations the other language reads as `name` (`getFoo` for `foo`)
    let spellings = std::iter::once(name.to_string())
        .chain(crate::accessors::property_spellings(name));
    spellings
        .flat_map(|n| index.named(&n).collect::<Vec<_>>())
        .map(|(p, f, d)| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (p, &f.package, &d.container, d.kind, &d.modifiers).hash(&mut h);
            h.finish()
        })
        .fold(0, u64::wrapping_add)
}

#[allow(clippy::too_many_arguments)]
fn file_pass(
    s: &State,
    path: &Path,
    rev: u64,
    text: Arc<str>,
    mut open: HashMap<PathBuf, Arc<str>>,
    snap: &Snapshot,
    root: &Path,
    targets: &[((Option<String>, String), usize)],
    stale: &dyn Fn() -> bool,
) -> Option<FileXref> {
    open.insert(path.to_path_buf(), text.clone());
    let texts = Texts::new(open);
    let cache = Cache::default();
    let started = Instant::now();
    let hash = key_hash(&text, targets);
    let valid = s
        .done
        .borrow()
        .get(path)
        .filter(|k| k.hash == hash)
        .and_then(|k| still_valid(s, path, k, &texts));
    let kept = valid.and_then(|generation| {
        let mut done = s.done.borrow_mut();
        let k = done.get_mut(path)?;
        k.generation = generation;
        k.used = s.touch();
        Some((k.refs.clone(), k.chains.clone(), k.usages.clone()))
    });
    let (refs, chains, usages) = match kept {
        Some(kept) => kept,
        None => {
            let mut kept = names_and_usages(
                s, path, hash, &text, &texts, &cache, snap, root, targets, stale,
            )?;
            kept.used = s.touch();
            let out = (kept.refs.clone(), kept.chains.clone(), kept.usages.clone());
            let mut done = s.done.borrow_mut();
            done.insert(path.to_path_buf(), kept);
            if done.len() > 24 {
                // the least recently used go
                let mut by_use: Vec<(u64, PathBuf)> =
                    done.iter().map(|(p, k)| (k.used, p.clone())).collect();
                by_use.sort();
                for (_, p) in by_use.into_iter().take(4) {
                    done.remove(&p);
                }
            }
            out
        }
    };
    // Hilt links every time: a change to a module elsewhere moves them
    let hilt = hilt_pass(s, &texts, &cache, path, root, stale)?;
    if std::env::var_os("DROID_LITE_XREF_LOG").is_some() {
        eprintln!("xref {} in {:?}", path.display(), started.elapsed());
    }
    Some(FileXref {
        path: path.to_path_buf(),
        rev,
        refs,
        chains,
        usages,
        hilt,
    })
}

/// What each name of the file means and where each of its declarations is used, with what that
/// depends on; `None` when cancelled.
#[allow(clippy::too_many_arguments)]
fn names_and_usages(
    s: &State,
    path: &Path,
    hash: u64,
    text: &str,
    texts: &Texts,
    cache: &Cache,
    snap: &Snapshot,
    root: &Path,
    targets: &[((Option<String>, String), usize)],
    stale: &dyn Fn() -> bool,
) -> Option<Kept> {
    // what each name in the file means, a step at a time
    let mut refs = Vec::new();
    let mut chains = HashMap::new();
    let mut from = 0;
    in_chunks(s, texts, cache, stale, |r| {
        let to = (from + STEP).min(text.len());
        let mut links = Vec::new();
        let got = r.refs_between(path, from, to, &mut links);
        if texts.missed() {
            return false;
        }
        refs.extend(got);
        chains.extend(links);
        from = to;
        from == text.len()
    })?;
    // the declarations behind each name it spells
    let spelled: Vec<&str> = words_of(text).into_iter().collect();
    let mut words = HashMap::new();
    in_chunks(s, texts, cache, stale, |r| {
        let Some(w) = spelled.get(words.len()) else {
            return true;
        };
        words.insert(w.to_string(), digest(r.index, w));
        words.len() == spelled.len()
    })?;
    // where each declaration is used: one read of each file for all of them
    let decls: Vec<DeclRef> = targets
        .iter()
        .map(|(_, o)| (path.to_path_buf(), *o))
        .collect();
    // every spelling the search reads files for (a Java setter is also a Kotlin property's), not
    // only the declared one: a new file that spells just one of them changes the count
    let mut names: Vec<String> = s
        .resolve(texts, cache, |r| r.names_of(&decls))
        .into_iter()
        .flatten()
        .chain(targets.iter().map(|((_, n), _)| n.clone()))
        .collect();
    names.sort();
    names.dedup();
    let mut usages: Usages = targets
        .iter()
        .map(|(k, _)| (k.clone(), Vec::new()))
        .collect();
    uses_in_files(
        s,
        texts,
        cache,
        stale,
        &snap.files,
        &decls,
        // KDoc links are for Find usages only: the count beside a declaration is of code
        false,
        |f, text, ti, at, _| {
            let l = super::found_line(f, text, at);
            let rel = f.strip_prefix(root).unwrap_or(f);
            usages.get_mut(&targets[ti].0).unwrap().push(Hit {
                name: l.text,
                detail: format!("{}:{}", rel.display(), l.line),
                path: f.to_path_buf(),
                offset: at,
                score: 0,
            });
        },
    )?;
    // where its names are declared, and every file read on the way (the type of a receiver,
    // a supertype)
    let mut deps = cache.files_read();
    for (_, _, r) in &refs {
        if let Res::Decls(v) = r {
            deps.extend(v.iter().map(|d| d.0.clone()));
        }
    }
    Some(Kept {
        hash,
        generation: snap.generation,
        own: snap.own,
        used: 0,
        deps,
        names,
        words,
        refs: Arc::new(refs),
        chains: Arc::new(chains),
        usages: Arc::new(usages),
    })
}

/// The index generation a kept result is good at: no file changed since that it read, that
/// now names one of its declarations, or that declares a name it spells anew. `None` when it
/// must be worked out again.
fn still_valid(s: &State, path: &Path, k: &Kept, texts: &Texts) -> Option<u64> {
    // under the lock only lookups; reading the changed files waits until it is let go
    let (now, changed) = {
        let index = s.index.read();
        let changed: Vec<Arc<Path>> = index.changed_since(k.generation)?;
        // the file's own entry: the declarations it was worked out for
        let (own, changed): (Vec<_>, Vec<_>) = changed.into_iter().partition(|p| **p == *path);
        if !own.is_empty() && own_digest(&index, path) != k.own {
            return None;
        }
        for p in &changed {
            if k.deps.contains(&**p) {
                return None;
            }
            let declared = index.files.get(&**p).into_iter().flat_map(|f| &f.decls);
            for d in declared {
                if k.words
                    .get(&d.name)
                    .is_some_and(|g| *g != digest(&index, &d.name))
                {
                    return None;
                }
                // a getter or setter is also the other language's property: a name this file
                // spells as that property (`p.foo` for `getFoo`) may mean it now
                if crate::accessors::property_spellings(&d.name).iter().any(|n| {
                    k.words
                        .get(n)
                        .is_some_and(|g| *g != digest(&index, n))
                }) {
                    return None;
                }
            }
        }
        (index.generation, changed)
    };
    let names_one = |p: &Path| {
        texts
            .read(p)
            .is_some_and(|t| k.names.iter().any(|n| t.contains(n.as_str())))
    };
    (!changed.iter().any(|p| names_one(p))).then_some(now)
}

fn to_hit(r: &Resolver, d: &DeclRef, root: &Path) -> Hit {
    let (name, detail) = r.describe(d).unwrap_or_default();
    let rel = d.0.strip_prefix(root).unwrap_or(&d.0);
    Hit {
        name,
        detail: if detail.is_empty() {
            rel.display().to_string()
        } else {
            detail
        },
        path: d.0.clone(),
        offset: d.1,
        score: 0,
    }
}

/// One Hilt link to describe, from the graph alone.
enum Want {
    /// A binding (at this offset) and the owner and place of each site that gets it.
    Injected(usize, Vec<(DeclRef, usize)>),
    /// An injection site: its owner, parameter and providers.
    Site(DeclRef, Option<usize>, Vec<DeclRef>),
}

/// What the graph says about the declarations of `path`; `None` when cancelled.
fn hilt_wants(graph: &HiltGraph, path: &Path, stale: &dyn Fn() -> bool) -> Option<Vec<Want>> {
    let mut wants = Vec::new();
    let Some((_, part)) = graph.files.get(path) else {
        return Some(wants);
    };
    let keys = graph.keys();
    for b in &part.providers {
        if stale() {
            return None;
        }
        let sites: Vec<(DeclRef, usize)> = keys
            .injected_in(b)
            .iter()
            .map(|s| (s.owner.clone(), s.at))
            .collect();
        if !sites.is_empty() {
            wants.push(Want::Injected(b.decl.1, sites));
        }
    }
    for site in &part.sites {
        if stale() {
            return None;
        }
        let providers: Vec<DeclRef> = keys
            .providers_of(site)
            .iter()
            .map(|b| b.decl.clone())
            .collect();
        if !providers.is_empty() {
            wants.push(Want::Site(site.owner.clone(), site.param, providers));
        }
    }
    Some(wants)
}

/// The Hilt links of one file: the project's graph brought up to date (only changed files are
/// read again, from disk before the lock is taken), then "injected in N places" on each
/// binding, and on each injection site the binding it gets. `None` when cancelled.
fn hilt_pass(
    s: &State,
    texts: &Texts,
    cache: &Cache,
    path: &Path,
    root: &Path,
    stale: &dyn Fn() -> bool,
) -> Option<Vec<HiltLink>> {
    let mut graph = s.graph.take();
    loop {
        if stale() {
            s.graph.replace(graph);
            return None;
        }
        texts.read_ahead(graph.upcoming(AHEAD));
        let t = Instant::now();
        let finished = s.with(texts, cache, |r| {
            graph.refresh(r, &|| t.elapsed() >= s.budget || stale())
        });
        s.read_missed(texts, cache);
        s.serve_waiting();
        std::thread::yield_now();
        if finished {
            break;
        }
    }
    // what the graph says, without the lock
    let wants = hilt_wants(&graph, path, stale);
    s.graph.replace(graph);
    let wants = wants?;
    // their names and types, a few at a time under the lock
    let mut links = Vec::new();
    // one link per declaration: a constructor's sites together, each to its providers
    let mut by_owner: Vec<(DeclRef, Vec<Hit>, Vec<String>)> = Vec::new();
    let mut i = 0;
    in_chunks(s, texts, cache, stale, |r| {
        let Some(want) = wants.get(i) else {
            return true;
        };
        match want {
            Want::Injected(at, sites) => {
                let n = sites.len();
                let hits = sites
                    .iter()
                    .map(|(owner, at)| {
                        let mut h = to_hit(r, owner, root);
                        h.offset = *at;
                        h
                    })
                    .collect();
                if texts.missed() {
                    return false;
                }
                links.push(HiltLink {
                    at: *at,
                    injected: true,
                    title: format!("Injected in {n} place{}", if n == 1 { "" } else { "s" }),
                    hits,
                });
            }
            Want::Site(owner, param, providers) => {
                let hits: Vec<Hit> = providers.iter().map(|d| to_hit(r, d, root)).collect();
                let ty = param.and_then(|i| r.param_type(owner, i));
                if texts.missed() {
                    return false;
                }
                match by_owner.iter_mut().find(|(o, _, _)| o == owner) {
                    Some((_, h, t)) => {
                        h.extend(hits);
                        t.extend(ty);
                    }
                    None => by_owner.push((owner.clone(), hits, ty.into_iter().collect())),
                }
            }
        }
        i += 1;
        i == wants.len()
    })?;
    for (owner, mut hits, types) in by_owner {
        hits.dedup_by(|a, b| a.path == b.path && a.offset == b.offset);
        let title = match (&hits[..], types.is_empty()) {
            // a constructor or `@Provides` function: what it needs
            (_, false) => format!("Dependencies: {}", types.join(", ")),
            ([one], true) => format!("Provided by {}", one.name),
            (_, true) => format!("{} providers", hits.len()),
        };
        links.push(HiltLink {
            at: owner.1,
            injected: false,
            title,
            hits,
        });
    }
    Some(links)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_java_caller_widening_a_number_may_be_the_same_call() {
        let call = |args: &[&str], java: bool| crate::resolve::LibCall {
            class: "LocationManager".into(),
            qualified: None,
            stars: Vec::new(),
            member: "f".into(),
            args: Some(args.iter().map(|a| vec![a.to_string()]).collect()),
            builtin: false,
            java,
            fallback: false,
            ..Default::default()
        };
        let kotlin = call(&["String", "Int", "Float"], false);
        assert!(
            super::may_be_same(&kotlin, &call(&["String", "Int", "Int"], true)),
            "0 for a float, in Java"
        );
        assert!(
            !super::may_be_same(&kotlin, &call(&["String", "Int", "Int"], false)),
            "not in Kotlin"
        );
    }

    use super::*;
    use crate::index::Index;
    use crate::words::TEST_NOW;

    /// The shared index of `files` (path, text) and their texts as open tabs.
    fn project(files: &[(&str, &str)]) -> (Shared, HashMap<PathBuf, Arc<str>>) {
        let (index, open) = build(files);
        let shared = Shared::default();
        shared.set(index);
        shared.settle();
        (shared, open)
    }

    fn build(files: &[(&str, &str)]) -> (Index, HashMap<PathBuf, Arc<str>>) {
        let mut index = Index::default();
        let mut open = HashMap::new();
        for (p, t) in files {
            index.update(Path::new(p), t);
            open.insert(PathBuf::from(p), Arc::from(*t));
        }
        (index, open)
    }

    /// A file changed: in the index and the open texts.
    fn change(shared: &Shared, open: &mut HashMap<PathBuf, Arc<str>>, path: &str, text: &str) {
        let (p, t) = (PathBuf::from(path), text.to_string());
        shared.change(move |i| i.update(&p, &t));
        shared.settle();
        open.insert(PathBuf::from(path), Arc::from(text));
    }

    fn pass(s: &State, path: &str, rev: u64, open: &HashMap<PathBuf, Arc<str>>) -> FileXref {
        let path = Path::new(path);
        let text = open[path].clone();
        let targets: Vec<((Option<String>, String), usize)> = crate::kotlin::scan_file(path, &text)
            .decls
            .iter()
            .map(|d| {
                (
                    (d.container.as_deref().map(String::from), d.name.clone()),
                    d.offset,
                )
            })
            .collect();
        let snap = s.snapshot(Path::new("/p"), path);
        file_pass(
            s,
            path,
            rev,
            text,
            open.clone(),
            &snap,
            Path::new("/p"),
            &targets,
            &|| false,
        )
        .unwrap()
    }

    /// What the `n`-th `name` (from 1) of `path` means, as `file:line` of each declaration.
    fn meaning(
        x: &FileXref,
        open: &HashMap<PathBuf, Arc<str>>,
        path: &str,
        name: &str,
        n: usize,
    ) -> String {
        let o = crate::refactor::occurrences(&open[Path::new(path)], name)[n - 1].start;
        match x.at(o) {
            Some(Res::Decls(v)) => v
                .iter()
                .map(|(p, at)| {
                    format!(
                        "{}:{}",
                        p.display(),
                        open[p][..*at].matches('\n').count() + 1
                    )
                })
                .collect::<Vec<_>>()
                .join(" "),
            Some(Res::Local(_)) => "local".into(),
            Some(Res::Lib(c)) => format!("lib:{}.{}", c.class, c.member),
            Some(Res::None) | None => "-".into(),
        }
    }

    #[test]
    fn a_project_read_again_never_reuses_a_result_of_the_old_index() {
        let (a, u) = ("/p/A.kt", "/p/U.kt");
        let use_a = "package a\nfun zz(x: A) = 1\n";
        let (shared, mut open) = project(&[(a, "package a\nclass A\n"), (u, use_a)]);
        let s = State::new(shared.clone(), None, Default::default());
        assert_eq!(
            meaning(&pass(&s, u, 1, &open), &open, u, "A", 1),
            "/p/A.kt:2"
        );
        // a checkout in a terminal moved A; the project is opened again (a fresh index, the
        // tab's version count starts again)
        let (index, again) = build(&[(a, "package a\n\n// moved\n\nclass A\n"), (u, use_a)]);
        shared.set(index);
        shared.settle();
        open = again;
        assert_eq!(
            meaning(&pass(&s, u, 1, &open), &open, u, "A", 1),
            "/p/A.kt:5"
        );
    }

    #[test]
    fn a_tab_with_other_text_at_the_same_version_is_worked_out_again() {
        let (a, u) = ("/p/A.kt", "/p/U.kt");
        let (shared, mut open) = project(&[
            (a, "package a\nclass A\n"),
            (u, "package a\nfun zz(x: A) = 1\n"),
        ]);
        let s = State::new(shared, None, Default::default());
        assert_eq!(
            meaning(&pass(&s, u, 1, &open), &open, u, "A", 1),
            "/p/A.kt:2"
        );
        // the index did not change, the tab's text did (a tab opened again)
        open.insert(
            PathBuf::from(u),
            Arc::from("package a\n\n\n\nfun zz(x: A) = 1\n"),
        );
        assert_eq!(
            meaning(&pass(&s, u, 1, &open), &open, u, "A", 1),
            "/p/A.kt:2"
        );
    }

    #[test]
    fn a_kept_result_follows_a_package_or_visibility_change_elsewhere() {
        let (f, u) = ("/p/F.kt", "/p/U.kt");
        let (shared, mut open) = project(&[
            (f, "package b\nclass Foo\n"),
            (u, "package a\nfun zz() = Foo()\n"),
        ]);
        let s = State::new(shared.clone(), None, Default::default());
        assert_eq!(meaning(&pass(&s, u, 1, &open), &open, u, "Foo", 1), "-");
        // only the `package` line of the other file changes
        change(&shared, &mut open, f, "package a\nclass Foo\n");
        assert_eq!(
            meaning(&pass(&s, u, 1, &open), &open, u, "Foo", 1),
            "/p/F.kt:2"
        );
        change(&shared, &mut open, f, "package a\nprivate class Foo\n");
        assert_eq!(
            meaning(&pass(&s, u, 1, &open), &open, u, "Foo", 1),
            "-",
            "private to its file"
        );
    }

    #[test]
    fn a_kept_result_follows_a_change_to_a_supertype_file_it_read() {
        let u = "/p/U.kt";
        let (shared, mut open) = project(&[
            (
                "/p/Base.kt",
                "package a\nopen class Base {\n    open fun go() = 1\n}\n",
            ),
            (
                "/p/Other.kt",
                "package a\nopen class Other {\n    open fun go() = 2\n}\n",
            ),
            ("/p/M.kt", "package a\nopen class M : Base()\n"),
            ("/p/C.kt", "package a\nclass C : M()\n"),
            (u, "package a\nfun zz(c: C) = c.go()\n"),
        ]);
        let s = State::new(shared.clone(), None, Default::default());
        assert_eq!(
            meaning(&pass(&s, u, 1, &open), &open, u, "go", 1),
            "/p/Base.kt:3"
        );
        // the class between C and the member changes its supertype; U spells neither
        change(
            &shared,
            &mut open,
            "/p/M.kt",
            "package a\nopen class M : Other()\n",
        );
        assert_eq!(
            meaning(&pass(&s, u, 1, &open), &open, u, "go", 1),
            "/p/Other.kt:3"
        );
    }

    #[test]
    fn a_name_whose_file_is_deleted_means_nothing_any_more() {
        let (f, u) = ("/p/F.kt", "/p/U.kt");
        let (shared, mut open) = project(&[
            (f, "package a\nclass Foo\n"),
            (u, "package a\nfun zz() = Foo()\n"),
        ]);
        let s = State::new(shared.clone(), None, Default::default());
        assert_eq!(
            meaning(&pass(&s, u, 1, &open), &open, u, "Foo", 1),
            "/p/F.kt:2"
        );
        shared.change(move |i| i.remove(Path::new(f)));
        shared.settle();
        open.remove(Path::new(f));
        assert_eq!(meaning(&pass(&s, u, 1, &open), &open, u, "Foo", 1), "-");
    }

    #[test]
    fn a_kept_result_shares_its_names_and_usages_not_a_copy() {
        let u = "/p/U.kt";
        let (shared, open) = project(&[(u, "package a\nclass A\nfun zz(x: A) = 1\n")]);
        let s = State::new(shared, None, Default::default());
        let (one, two) = (pass(&s, u, 1, &open), pass(&s, u, 2, &open));
        assert!(Arc::ptr_eq(&one.refs, &two.refs));
        assert!(Arc::ptr_eq(&one.usages, &two.usages));
    }

    /// Set when the test that holds it ends (passed or failed): a long pass it started stops
    /// then, on that signal, not after a guessed time.
    struct EndOfTest(Arc<std::sync::atomic::AtomicBool>);

    impl EndOfTest {
        fn new() -> EndOfTest {
            EndOfTest(Arc::default())
        }
        fn flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
            self.0.clone()
        }
    }

    impl Drop for EndOfTest {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// How long a test waits for a signal before it fails: long, so a loaded machine does not
    /// fail it; a passing test never waits it out.
    const SIGNAL: Duration = Duration::from_secs(60);

    #[test]
    fn a_request_someone_waits_for_runs_between_chunks_of_a_long_pass() {
        use std::sync::atomic::AtomicBool;
        let end = EndOfTest::new();
        let mut x = Xref::start(Shared::default(), None);
        let served = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = channel();
        let (started_tx, started_rx) = channel();
        let (flag, ended) = (served.clone(), end.flag());
        x.submit(FILE, move |s, stale| {
            let (texts, cache) = (Texts::default(), Cache::default());
            // chunk after chunk until the request ran (or the test ended)
            let _ = in_chunks(s, &texts, &cache, stale, |_| {
                let _ = started_tx.send(());
                std::thread::sleep(Duration::from_millis(1));
                flag.load(Ordering::SeqCst) || ended.load(Ordering::SeqCst)
            });
            let _ = done_tx.send(flag.load(Ordering::SeqCst));
        });
        // the request is sent only once the pass is in its chunks
        assert_eq!(started_rx.recv_timeout(SIGNAL), Ok(()), "the pass started");
        let (tx, rx) = channel();
        let flag = served.clone();
        x.submit("find", move |_, _| {
            flag.store(true, Ordering::SeqCst);
            let _ = tx.send(());
        });
        assert_eq!(
            rx.recv_timeout(SIGNAL),
            Ok(()),
            "answered before the pass ended"
        );
        assert_eq!(
            done_rx.recv_timeout(SIGNAL),
            Ok(true),
            "the pass went on after it"
        );
    }

    #[test]
    fn a_second_request_runs_between_chunks_of_one_served_inside_a_long_pass() {
        use std::sync::atomic::AtomicBool;
        let end = EndOfTest::new();
        let mut x = Xref::start(Shared::default(), None);
        let (hovered, found) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let (pass_tx, pass_rx) = channel();
        let (find_tx, find_rx) = channel();
        let (done_tx, done_rx) = channel();
        let (flag, ended) = (found.clone(), end.flag());
        x.submit(FILE, move |s, stale| {
            let (texts, cache) = (Texts::default(), Cache::default());
            let _ = in_chunks(s, &texts, &cache, stale, |_| {
                let _ = pass_tx.send(());
                flag.load(Ordering::SeqCst) || ended.load(Ordering::SeqCst)
            });
        });
        assert_eq!(pass_rx.recv_timeout(SIGNAL), Ok(()), "the pass started");
        // a long Find, served between the pass's chunks
        let (flag, done, ended) = (hovered.clone(), found.clone(), end.flag());
        x.submit("find", move |s, stale| {
            let (texts, cache) = (Texts::default(), Cache::default());
            let _ = in_chunks(s, &texts, &cache, stale, |_| {
                let _ = find_tx.send(());
                flag.load(Ordering::SeqCst) || ended.load(Ordering::SeqCst)
            });
            done.store(true, Ordering::SeqCst);
            let _ = done_tx.send(flag.load(Ordering::SeqCst));
        });
        assert_eq!(find_rx.recv_timeout(SIGNAL), Ok(()), "the find started");
        let (tx, rx) = channel();
        let flag = hovered.clone();
        x.submit("hover", move |_, _| {
            flag.store(true, Ordering::SeqCst);
            let _ = tx.send(());
        });
        assert_eq!(
            rx.recv_timeout(SIGNAL),
            Ok(()),
            "answered before the find ended"
        );
        assert_eq!(
            done_rx.recv_timeout(SIGNAL),
            Ok(true),
            "the find went on after it"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn the_worker_runs_below_the_editors_priority() {
        let mut x = Xref::start(Shared::default(), None);
        let (tx, rx) = channel();
        x.submit("qos", move |_, _| {
            let mut class = libc::qos_class_t::QOS_CLASS_UNSPECIFIED;
            let mut rel = 0;
            unsafe {
                libc::pthread_get_qos_class_np(libc::pthread_self(), &mut class, &mut rel);
            }
            let _ = tx.send(class as u32);
        });
        assert_eq!(
            rx.recv_timeout(SIGNAL),
            Ok(libc::qos_class_t::QOS_CLASS_UTILITY as u32)
        );
    }

    #[test]
    fn a_kept_result_gets_the_hilt_links_of_now() {
        let (m, h) = ("/p/src/main/java/a/Mod.kt", "/p/src/main/java/a/Holder.kt");
        let module = |q: &str| {
            format!(
                "package a\n@Module\nobject Mod {{\n    @Provides @Named(\"{q}\") fun io(): String = \"\"\n}}\n"
            )
        };
        let holder =
            "package a\nclass Holder @Inject constructor(@Named(\"a\") val value: String)\n";
        let (shared, mut open) = project(&[(m, &module("a")), (h, holder)]);
        let s = State::new(shared.clone(), None, Default::default());
        let links = |x: &FileXref| -> Vec<String> {
            x.hilt
                .iter()
                .filter(|l| !l.injected)
                .map(|l| l.title.clone())
                .collect()
        };
        assert_eq!(links(&pass(&s, h, 1, &open)), ["Dependencies: String"]);
        change(&shared, &mut open, m, &module("b"));
        assert!(
            links(&pass(&s, h, 1, &open)).is_empty(),
            "@Named(\"b\") is not what it asks for"
        );
        change(&shared, &mut open, m, &module("a"));
        assert_eq!(links(&pass(&s, h, 1, &open)), ["Dependencies: String"]);
    }

    #[test]
    fn a_name_declared_later_is_found() {
        let u = "/p/U.kt";
        let (shared, mut open) = project(&[(u, "package a\nfun zz() = Foo()\n")]);
        let s = State::new(shared.clone(), None, Default::default());
        assert_eq!(meaning(&pass(&s, u, 1, &open), &open, u, "Foo", 1), "-");
        // an unrelated change keeps the kept result
        change(&shared, &mut open, "/p/B.kt", "package a\nclass Bar\n");
        let kept = s.done.borrow()[Path::new(u)].generation;
        pass(&s, u, 1, &open);
        assert!(
            s.done.borrow()[Path::new(u)].generation > kept,
            "reused, now known good later"
        );
        change(&shared, &mut open, "/p/F.kt", "package a\nclass Foo\n");
        assert_eq!(
            meaning(&pass(&s, u, 1, &open), &open, u, "Foo", 1),
            "/p/F.kt:2"
        );
    }

    #[test]
    fn short_lock_holds_give_the_same_result() {
        let a = "/p/A.kt";
        let mut text = String::from("package a\nclass A {\n    fun go() = 1\n}\n");
        for n in 0..80 {
            text.push_str(&format!("fun f{n}(x: A) = x.go()\n"));
        }
        let (shared, open) = project(&[(a, &text)]);
        let mut long = State::new(shared.clone(), None, Default::default());
        long.budget = Duration::from_secs(60);
        let one = pass(&long, a, 1, &open);
        let mut short = State::new(shared, None, Default::default());
        short.budget = Duration::ZERO;
        let other = pass(&short, a, 1, &open);
        assert_eq!(format!("{:?}", one.refs), format!("{:?}", other.refs));
        assert_eq!(one.usages[&(None, "A".to_string())].len(), 80);
        assert_eq!(other.usages[&(None, "A".to_string())].len(), 80);
        assert!(
            short.holds.get() >= (text.len() / STEP) as u64 + 2 * long.holds.get(),
            "{} holds with no time to spare, {} with a minute",
            short.holds.get(),
            long.holds.get()
        );
    }

    #[test]
    fn a_task_that_panics_leaves_the_worker_running() {
        let mut x = Xref::start(Shared::default(), None);
        let (tx, rx) = channel::<u8>();
        x.submit("a", move |_, _| {
            let _reply = tx;
            panic!("a bug in a task");
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(10)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected),
            "its reply closes, nobody waits forever"
        );
        let (tx, rx) = channel();
        x.submit("b", move |_, _| {
            let _ = tx.send(1);
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(1));
        // and cancelled ones never answer
        let (tx, rx) = channel::<u8>();
        let (gate_tx, gate) = channel::<()>();
        x.submit("c", move |_, _| {
            let _ = gate.recv();
        });
        x.submit("d", move |_, _| {
            let _ = tx.send(1);
        });
        x.cancel_all();
        // "c" may be cancelled before it starts: then nobody waits at the gate
        let _ = gate_tx.send(());
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(10)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn a_kept_count_of_a_java_setter_follows_a_file_that_spells_only_the_kotlin_property() {
        // r5 #8: the count was kept while a new `p.count = 1` (no `setCount` in the file) came
        let (j, u, v) = ("/p/Prefs.java", "/p/U.kt", "/p/V.kt");
        let java = "package a;\npublic class Prefs {\n    public int getCount() { return 0; }\n    public void setCount(int c) {}\n}\n";
        let (shared, mut open) = project(&[(j, java), (u, "package a\nfun holder(): Prefs = Prefs()\n")]);
        let s = State::new(shared.clone(), None, Default::default());
        let key = (Some("Prefs".to_string()), "setCount".to_string());
        let writes = |s: &State, open: &HashMap<PathBuf, Arc<str>>| pass(s, j, 1, open).usages[&key].len();
        assert_eq!(writes(&s, &open), 0);
        // the file names neither the class nor a Java accessor: only `count`
        change(&shared, &mut open, v, "package a\nfun yy() { holder().count = 1 }\n");
        assert_eq!(writes(&s, &open), 1, "the new file's write");
        shared.change(move |i| i.remove(Path::new(v)));
        shared.settle();
        open.remove(Path::new(v));
        assert_eq!(writes(&s, &open), 0, "and gone again");
    }

    #[test]
    fn find_usages_of_a_getter_and_setter_lists_each_place_once_and_not_another_property() {
        // r5 #7: one `prefs.count++` means both accessors
        let prefs = "package a;\npublic class Prefs {\n    public int getCount() { return 0; }\n    public void setCount(int c) {}\n}\n";
        let other = "package a\nclass Other {\n    var count = 0\n}\n";
        let sync = "package a\nclass Sync(val prefs: Prefs, val o: Other) {\n    fun run() {\n        prefs.count++\n        prefs.getCount()\n        prefs.setCount(1)\n        o.count = 2\n    }\n}\n";
        let (dir, shared, words) = disk_project(
            "pair",
            &[("Prefs.java", prefs), ("Other.kt", other), ("Sync.kt", sync)],
        );
        let mut x = Xref::start_with(shared, None, words);
        let targets = vec![
            (dir.join("Prefs.java"), prefs.find("getCount").unwrap()),
            (dir.join("Prefs.java"), prefs.find("setCount").unwrap()),
        ];
        let (tx, rx) = channel();
        x.find_usages_of("find", targets, HashMap::new(), dir.clone(), move |f| {
            let _ = tx.send(f);
        });
        let found = rx.recv_timeout(Duration::from_secs(20)).unwrap();
        let got: Vec<(String, usize)> = found
            .iter()
            .map(|f| (f.path.file_name().unwrap().to_string_lossy().into_owned(), f.line))
            .collect();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            got,
            [
                ("Prefs.java".to_string(), 3),
                ("Prefs.java".to_string(), 4),
                ("Sync.kt".to_string(), 4),
                ("Sync.kt".to_string(), 5),
                ("Sync.kt".to_string(), 6),
            ]
        );
    }

    #[test]
    fn a_kept_result_follows_a_new_acronym_getter() {
        // r6 #2: `zv.urlString` on an unknown receiver; `Prefs` gets a `getURLString()` (the class itself was
        // there before, and the file's own names are in no text of Prefs.java)
        let (t, j) = ("/p/T.kt", "/p/Prefs.java");
        let kt = "package c\n// Prefs\nclass Zq {\n    val zv = make()\n    fun zf() {\n        every { zv.urlString } answers { 1 }\n    }\n}\n";
        let (shared, mut open) = project(&[
            (t, kt),
            (j, "package a;\npublic class Prefs {\n    public int getFoo() { return 0; }\n}\n"),
        ]);
        let s = State::new(shared.clone(), None, Default::default());
        assert_eq!(meaning(&pass(&s, t, 1, &open), &open, t, "urlString", 1), "-");
        change(
            &shared,
            &mut open,
            j,
            "package a;\npublic class Prefs {\n    public int getFoo() { return 0; }\n    public String getURLString() { return null; }\n}\n",
        );
        assert_eq!(
            meaning(&pass(&s, t, 1, &open), &open, t, "urlString", 1),
            "/p/Prefs.java:4"
        );
    }

    /// A file that needs more files than are kept is read to its end: each new try starts with
    /// the files of the one before (each link of `f0().go()` is known only one try later).
    #[test]
    fn a_file_that_needs_more_files_than_are_kept_ends_after_a_few_tries() {
        let mut files: Vec<(String, String)> = (0..260)
            .map(|k| (format!("W{k}.kt"), format!("package a\nclass W{k} {{\n    fun go() {{}}\n}}\n")))
            .collect();
        for k in 0..8 {
            files.push((format!("F{k}.kt"), format!("package a\nfun f{k}() = f{}()\n", k + 1)));
        }
        files.push(("F8.kt".into(), "package a\nfun f8() = W7()\n".into()));
        let calls: String = (0..260).map(|k| format!("    W{k}().go()\n")).collect();
        files.push(("Use.kt".into(), format!("package a\nfun use() {{\n{calls}    f0().go()\n}}\n")));
        let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let (dir, shared, words) = disk_project("wide", &refs);
        let s = State::new(shared, None, words);
        let go = files[7].1.find("go").unwrap();
        let mut lines = Vec::new();
        let ended = uses_in_files(
            &s,
            &Texts::new(HashMap::new()),
            &Cache::default(),
            &|| s.holds.get() > 40,
            &[dir.join("Use.kt")],
            &[(dir.join("W7.kt"), go)],
            false,
            |_, text, _, at, _| lines.push(text[..at].matches('\n').count() + 1),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ended.is_some(), "still not done after {} tries", s.holds.get());
        assert_eq!(lines, [10, 263]);
    }

    #[test]
    fn a_search_of_files_that_spell_nothing_checks_for_a_stop_between_its_batches() {
        // r6 #6: no file has a candidate, the search still asks `stale` once per batch of files
        let files: Vec<(String, String)> = (0..4 * AHEAD)
            .map(|k| (format!("F{k:03}.kt"), format!("package a\nfun yy{k}() = 2\n")))
            .chain([("A.kt".to_string(), "package a\nclass A\n".to_string())])
            .collect();
        let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let (dir, shared, words) = disk_project("sparse", &refs);
        let s = State::new(shared, None, words);
        let paths: Vec<PathBuf> = files.iter().map(|(n, _)| dir.join(n)).collect();
        let asked = std::cell::Cell::new(0usize);
        let stale = || {
            asked.set(asked.get() + 1);
            false
        };
        let a = dir.join("A.kt");
        let at = files[4 * AHEAD].1.find("class A").unwrap() + 6;
        let r = uses_in_files(
            &s,
            &Texts::new(HashMap::new()),
            &Cache::default(),
            &stale,
            &paths,
            &[(a, at)],
            false,
            |_, _, _, _, _| {},
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(r.is_some());
        assert!(asked.get() >= 4, "asked {} times for {} files", asked.get(), paths.len());
        // and a stop that comes after the first empty batch ends it there
        let (dir, shared, words) = disk_project("sparse2", &refs);
        let s = State::new(shared, None, words);
        let paths: Vec<PathBuf> = files.iter().map(|(n, _)| dir.join(n)).collect();
        let a = dir.join("A.kt");
        let asked = std::cell::Cell::new(0usize);
        let stop_after_first_batch = || {
            asked.set(asked.get() + 1);
            asked.get() >= 2
        };
        let statted = std::rc::Rc::new(std::cell::RefCell::new(Vec::<PathBuf>::new()));
        let seen = statted.clone();
        STAT_HOOK.with(|h| *h.borrow_mut() = Some(Box::new(move |f| seen.borrow_mut().push(f.to_path_buf()))));
        let stopped = uses_in_files(
            &s,
            &Texts::new(HashMap::new()),
            &Cache::default(),
            &stop_after_first_batch,
            &paths,
            &[(a, at)],
            false,
            |_, _, _, _, _| {},
        );
        STAT_HOOK.with(|h| *h.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(stopped.is_none(), "the search was stopped");
        assert_eq!(asked.get(), 2, "at the first batch's end");
        let statted = statted.borrow();
        assert_eq!(statted.len(), AHEAD, "one batch of files was statted, none of the second");
        assert!(statted.iter().all(|p| paths[..AHEAD].contains(p)));
    }

    #[test]
    fn words_kept_for_a_file_that_changed_after_its_stamp_are_not_trusted() {
        // r8 #4: `keep_words` takes the stamp again
        let (dir, shared, words) = disk_project("rechanged", &[("A.kt", "package a\nclass A\n")]);
        let s = State::new(shared, None, words.clone());
        let v = dir.join("A.kt");
        let (st, _) = stamp(&v).unwrap();
        std::fs::write(&v, "package a\nclass AA(val n: Int)\n").unwrap();
        let project = words.project();
        keep_words(&s, project, &v, st, true, "package a\nclass A\n");
        let trusted = words.lock().words().kept(&v).is_some();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!trusted, "its words are of the older file");
    }

    #[test]
    fn a_search_with_and_without_the_word_index_and_after_a_checkout_finds_the_same_files() {
        // r9 #8: 600 files on disk, 6 of them use A; a checkout changes 5 more
        let files: Vec<(String, String)> = std::iter::once(("A.kt".to_string(), "package a\nclass A\n".to_string()))
            .chain((0..600).map(|k| {
                let ty = if k % 100 == 0 { "A" } else { "Int" };
                (format!("V{k:03}.kt"), format!("package a\nfun yy{k}(x: {ty}) = 2\n"))
            }))
            .collect();
        let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let (dir, shared, words) = disk_project("cwc", &refs);
        let paths: Vec<PathBuf> = files.iter().map(|(n, _)| dir.join(n)).collect();
        let search = |s: &State| {
            crate::resolve::DISK_READS.with(|n| n.set(0));
            crate::words::ID_LOOKUPS.with(|n| n.set(0));
            let mut hits = uses_of_class_a(s, &Texts::new(HashMap::new()), &dir, &paths);
            hits.sort();
            (
                hits,
                crate::resolve::DISK_READS.with(|n| n.get()),
                crate::words::ID_LOOKUPS.with(|n| n.get()),
            )
        };
        let cold = State::new(shared.clone(), None, Default::default());
        let warm = State::new(shared.clone(), None, words.clone());
        let (cold_hits, cold_reads, _) = search(&cold);
        let (warm_hits, warm_reads, warm_lookups) = search(&warm);
        // the names' ids are asked of the dictionary once for the 38 batches, not once each
        assert!(warm_lookups <= 2, "{warm_lookups} lookups");
        assert_eq!(warm_hits, cold_hits, "the same files");
        assert_eq!(cold_hits.len(), 6);
        assert!(cold_reads >= 600, "without the index every file is read ({cold_reads})");
        assert!(warm_reads <= 10, "with it only the files that spell A ({warm_reads})");
        // a checkout rewrites 5 files so that they use A
        let before = words.lock().read;
        let changed: Vec<PathBuf> = (1..=5).map(|k| dir.join(format!("V{k:03}.kt"))).collect();
        for p in &changed {
            std::fs::write(p, "package a\nfun zz(x: A) = 3\n").unwrap();
        }
        words.changed(changed);
        let t = Instant::now();
        while words.lock().read < before + 5 {
            assert!(t.elapsed() < Duration::from_secs(20), "the checkout is never read");
            std::thread::sleep(Duration::from_millis(5));
        }
        let (after_warm, _, _) = search(&warm);
        let (after_cold, _, _) = search(&cold);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(after_warm, after_cold, "the same files after the checkout");
        assert_eq!(after_warm.len(), 11);
    }

    #[test]
    fn a_negative_lookup_rechecks_a_file_changed_after_its_stat_in_the_batch() {
        // r12 #1: V.kt is rewritten (`B` to `A`, the same size) right after its stat
        let (dir, shared, words) = disk_project(
            "negative",
            &[
                ("A.kt", "package a\nclass A\n"),
                ("V.kt", "package a\nfun yy(x: B) = 2\nclass B\n"),
            ],
        );
        let v = dir.join("V.kt");
        let rewritten = std::cell::Cell::new(false);
        let target = v.clone();
        STAT_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |f| {
                if f == target && !rewritten.replace(true) {
                    std::fs::write(f, "package a\nfun yy(x: A) = 2\nclass B\n").unwrap();
                }
            }))
        });
        let s = State::new(shared, None, words);
        let files = vec![dir.join("A.kt"), v];
        let found = uses_of_class_a(&s, &Texts::new(HashMap::new()), &dir, &files);
        STAT_HOOK.with(|h| *h.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(found, ["V.kt"], "the file the index called a negative was read again");
    }

    #[test]
    fn a_search_refreshes_its_ids_when_the_dictionary_is_swapped_for_an_equally_big_one() {
        // r14 #8: between two batches the index's words are another dictionary with the same
        // number of words, `A` under another id
        let files: Vec<(String, String)> = std::iter::once(("A.kt".to_string(), "package a\nclass A\n".to_string()))
            .chain((0..40).map(|k| {
                let ty = if k % 10 == 0 { "A" } else { "Int" };
                (format!("V{k:02}.kt"), format!("package a\nfun yy{k}(x: {ty}) = 2\n"))
            }))
            .collect();
        let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let (dir, shared, words) = disk_project("swap", &refs);
        let paths: Vec<PathBuf> = files.iter().map(|(n, _)| dir.join(n)).collect();
        // two dictionaries of the same words and files (so the same number of words): `A` first
        // in one, last in the other, and id 0 of the second a word no file spells
        let mut rest: Vec<&str> = files
            .iter()
            .flat_map(|(_, t)| words_of(t))
            .collect::<std::collections::BTreeSet<&str>>()
            .into_iter()
            .filter(|w| *w != "A")
            .collect();
        rest.insert(0, "zzz_absent");
        let build = |order: &[&str]| {
            let mut d = crate::words::Words::default();
            d.set_words(Path::new("/seed"), None, false, order);
            for (p, (_, t)) in paths.iter().zip(&files) {
                let (st, trusted) = stamp(p).unwrap();
                let all: Vec<&str> = words_of(t).into_iter().collect();
                d.set_words(p, Some(st), trusted, &all);
            }
            d
        };
        let mut first_order = vec!["A"];
        first_order.extend(rest.iter().copied());
        let mut second_order = rest.clone();
        second_order.push("A");
        let (first, second) = (build(&first_order), build(&second_order));
        assert_eq!(first.version().1, second.version().1, "equally big");
        drop(words.swap_words(first));
        let second = std::cell::RefCell::new(Some(second));
        let w = words.clone();
        let later = paths[AHEAD + 1].clone();
        STAT_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |f| {
                if f == later
                    && let Some(d) = second.borrow_mut().take()
                {
                    drop(w.swap_words(d));
                }
            }))
        });
        let s = State::new(shared, None, words);
        let mut hits = uses_of_class_a(&s, &Texts::new(HashMap::new()), &dir, &paths);
        STAT_HOOK.with(|h| *h.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
        hits.sort();
        let want: Vec<String> = (0..40).filter(|k| k % 10 == 0).map(|k| format!("V{k:02}.kt")).collect();
        assert_eq!(hits, want, "the hits of both batches");
    }

    /// The declarations of `text` as a tab passes them.
    fn targets_of(path: &str, text: &str) -> Vec<((Option<String>, String), usize)> {
        crate::kotlin::scan_file(Path::new(path), text)
            .decls
            .iter()
            .map(|d| {
                (
                    (d.container.as_deref().map(String::from), d.name.clone()),
                    d.offset,
                )
            })
            .collect()
    }

    fn uses_of_a(x: &FileXref) -> usize {
        x.usages[&(None, "A".to_string())].len()
    }

    #[test]
    fn a_result_for_declarations_of_an_older_text_is_not_kept_for_the_new_ones() {
        let (u, v) = ("/p/U.kt", "/p/V.kt");
        let old = "package a\nclass A\n";
        let new = "package a\n// a line typed above\nclass A\n";
        let (shared, mut open) = project(&[(u, old), (v, "package a\nfun yy(x: A) = 2\n")]);
        let s = State::new(shared.clone(), None, Default::default());
        change(&shared, &mut open, u, new);
        // the tab's symbols are still those of the old text (offsets above the typed line)
        let snap = s.snapshot(Path::new("/p"), Path::new(u));
        let text = open[Path::new(u)].clone();
        let stale_targets = targets_of(u, old);
        let first = file_pass(
            &s,
            Path::new(u),
            1,
            text,
            open.clone(),
            &snap,
            Path::new("/p"),
            &stale_targets,
            &|| false,
        )
        .unwrap();
        assert!(
            first
                .usages
                .get(&(None, "A".to_string()))
                .is_none_or(|v| v.is_empty())
        );
        // then the tab settles: same text, its own declarations
        assert_eq!(uses_of_a(&pass(&s, u, 2, &open)), 1);
    }

    #[test]
    fn a_result_worked_out_before_the_index_had_the_file_is_not_kept() {
        let (u, v) = ("/p/U.kt", "/p/V.kt");
        let new = "package a\n// a line typed above\nclass A\n";
        let (shared, mut open) = project(&[
            (u, "package a\nclass A\n"),
            (v, "package a\nfun yy(x: A) = 2\n"),
        ]);
        let s = State::new(shared.clone(), None, Default::default());
        // the tab's text and symbols changed; the index still has the old place of A
        open.insert(PathBuf::from(u), Arc::from(new));
        pass(&s, u, 1, &open);
        // the index catches up; the text is the same
        change(&shared, &mut open, u, new);
        assert_eq!(uses_of_a(&pass(&s, u, 1, &open)), 1);
    }

    #[test]
    fn a_file_added_after_the_pass_started_is_seen_by_the_next_pass() {
        let u = "/p/U.kt";
        let (shared, mut open) = project(&[(u, "package a\nclass A\n")]);
        let s = State::new(shared.clone(), None, Default::default());
        let snap = s.snapshot(Path::new("/p"), Path::new(u));
        // created between the file list and the rest of the pass
        change(
            &shared,
            &mut open,
            "/p/V.kt",
            "package a\nfun yy(x: A) = 2\n",
        );
        let text = open[Path::new(u)].clone();
        let targets = targets_of(u, &text);
        let first = file_pass(
            &s,
            Path::new(u),
            1,
            text,
            open.clone(),
            &snap,
            Path::new("/p"),
            &targets,
            &|| false,
        )
        .unwrap();
        assert_eq!(uses_of_a(&first), 0, "not in the list it started from");
        assert_eq!(uses_of_a(&pass(&s, u, 1, &open)), 1);
    }

    #[test]
    fn the_least_recently_used_kept_result_goes_first() {
        let names: Vec<String> = (0..25).map(|n| format!("/p/F{n}.kt")).collect();
        let texts: Vec<String> = (0..25)
            .map(|n| format!("package a\nclass C{n}\n"))
            .collect();
        let files: Vec<(&str, &str)> = names
            .iter()
            .zip(&texts)
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect();
        let (shared, open) = project(&files);
        let s = State::new(shared, None, Default::default());
        for p in &names[..24] {
            pass(&s, p, 1, &open);
        }
        // the oldest one is used again, then a 25th comes
        pass(&s, &names[0], 1, &open);
        pass(&s, &names[24], 1, &open);
        let done = s.done.borrow();
        assert!(done.contains_key(Path::new(&names[0])), "used last but one");
        assert!(!done.contains_key(Path::new(&names[1])));
        assert!(done.contains_key(Path::new(&names[24])));
    }

    #[test]
    fn a_project_switch_drops_what_the_worker_kept() {
        let u = "/p/src/main/java/a/U.kt";
        let text = "package a\nclass U @Inject constructor()\n";
        let (shared, open) = project(&[(u, text)]);
        let mut x = Xref::start(shared, None);
        let (tx, rx) = channel();
        x.submit("probe", move |s, _| {
            let snap = s.snapshot(Path::new("/p"), Path::new(u));
            let text = open[Path::new(u)].clone();
            let targets = targets_of(u, &text);
            file_pass(
                s,
                Path::new(u),
                1,
                text,
                open.clone(),
                &snap,
                Path::new("/p"),
                &targets,
                &|| false,
            );
            let _ = tx.send((s.done.borrow().len(), s.graph.borrow().files.len()));
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok((1, 1)));
        x.cancel_all();
        let (tx, rx) = channel();
        x.submit("probe", move |s, _| {
            let _ = tx.send((s.done.borrow().len(), s.graph.borrow().files.len()));
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok((0, 0)));
    }

    #[test]
    fn a_file_from_disk_is_read_while_the_editor_can_change_the_index() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!("droid-lite-xref-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (b, c, u) = (dir.join("Base.kt"), dir.join("C.kt"), dir.join("U.kt"));
        let base = "package a\nopen class Base {\n    fun go() = 1\n}\n";
        let (c_text, u_text) = (
            "package a\nclass C : Base()\n",
            "package a\nfun zz(c: C) = c.go()\n",
        );
        std::fs::write(&c, c_text).unwrap();
        // a slow disk: reading Base.kt waits until it is written
        let fifo = std::ffi::CString::new(b.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let mut index = Index::default();
        for (p, t) in [(&b, base), (&c, c_text), (&u, u_text)] {
            index.update(p, t);
        }
        let shared = Shared::default();
        shared.set(index);
        shared.settle();
        let open: HashMap<PathBuf, Arc<str>> = [(u.clone(), Arc::from(u_text))].into();
        let (inner, path) = (shared.clone(), u.clone());
        let pass = std::thread::spawn(move || {
            let s = State::new(inner, None, Default::default());
            let snap = Snapshot {
                generation: s.index.read().generation,
                files: Arc::new(vec![path.clone()]),
                own: 0,
            };
            let text = open[&path].clone();
            let targets = targets_of(path.to_str().unwrap(), &text);
            let root = path.parent().unwrap().to_path_buf();
            let x = file_pass(
                &s,
                &path,
                1,
                text,
                open.clone(),
                &snap,
                &root,
                &targets,
                &|| false,
            );
            (x.unwrap(), open)
        });
        // the worker has Base.kt open once a writer can open it without waiting (never forever)
        let t = Instant::now();
        let mut writer = loop {
            use std::os::unix::fs::OpenOptionsExt;
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&b)
            {
                Ok(w) => break w,
                Err(_) if t.elapsed() < Duration::from_secs(10) => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("the worker never read Base.kt: {e}"),
            }
        };
        // the editor queues a change while the worker waits for the disk
        shared.update(&dir.join("D.kt"), "package a\nclass D\n");
        let free = shared.flush();
        std::io::Write::write_all(&mut writer, base.as_bytes()).unwrap();
        drop(writer);
        let (x, mut open) = pass.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(free, "the index was locked while the disk was read");
        open.insert(b.clone(), Arc::from(base));
        let go = meaning(&x, &open, u.to_str().unwrap(), "go", 1);
        assert_eq!(go, format!("{}:3", b.display()));
    }

    #[test]
    fn hilt_links_stop_when_cancelled() {
        let h = "/p/src/main/java/a/Holder.kt";
        let text = "package a\nclass Dep @Inject constructor()\nclass Holder @Inject constructor(val dep: Dep)\n";
        let (shared, open) = project(&[(h, text)]);
        let index = shared.read();
        let texts = Texts::new(open);
        let r = Resolver::new(&index, &texts);
        let mut g = HiltGraph::default();
        while !g.refresh(&r, &|| false) {}
        assert!(hilt_wants(&g, Path::new(h), &|| false).is_some_and(|w| w.len() == 2));
        assert!(hilt_wants(&g, Path::new(h), &|| true).is_none());
    }

    /// A project folder with V.kt (`before`, its time set back ten seconds) and U.kt, a
    /// worker state over it, and a pass over U with the open text given.
    fn spell_project(name: &str, before: &str, old: bool) -> (PathBuf, PathBuf, PathBuf, State) {
        let dir =
            std::env::temp_dir().join(format!("droid-lite-xref-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (u, v) = (dir.join("U.kt"), dir.join("V.kt"));
        std::fs::write(&v, before).unwrap();
        if old {
            let back = std::time::SystemTime::now() - Duration::from_secs(10);
            let f = std::fs::File::options().write(true).open(&v).unwrap();
            f.set_modified(back).unwrap();
        }
        let shared = Shared::default();
        let mut index = Index::default();
        index.update(&v, before);
        index.update(&u, "package a\nclass A\n");
        shared.set(index);
        shared.settle();
        (dir, u, v, State::new(shared, None, Default::default()))
    }

    fn pass_u(s: &State, root: &Path, u: &Path, text: &str) -> usize {
        let open: HashMap<PathBuf, Arc<str>> = [(u.to_path_buf(), Arc::from(text))].into();
        let snap = s.snapshot(root, u);
        let targets = targets_of(u.to_str().unwrap(), text);
        let x = file_pass(
            s,
            u,
            1,
            Arc::from(text),
            open,
            &snap,
            root,
            &targets,
            &|| false,
        );
        uses_of_a(&x.unwrap())
    }

    /// The words kept for `v`, by address: a file read again gets new ones.
    fn kept_spelling(s: &State, v: &Path) -> Option<usize> {
        s.words.lock().words().kept(v)
    }

    #[test]
    fn an_unchanged_file_that_spells_none_of_the_names_is_not_read_again() {
        let (dir, u, v, s) = spell_project("unchanged", "package a\nfun yy(x: Int) = 2\n", true);
        assert_eq!(pass_u(&s, &dir, &u, "package a\nclass A\n"), 0);
        let first = kept_spelling(&s, &v);
        assert!(first.is_some(), "an old file's spelling is kept");
        // the open file changes below A: its usages are looked for again, V is not read
        let reads = crate::resolve::DISK_READS.with(|n| n.replace(0));
        assert!(reads >= 1, "the first pass read V ({reads})");
        assert_eq!(pass_u(&s, &dir, &u, "package a\nclass A\n// 1\n"), 0);
        assert_eq!(kept_spelling(&s, &v), first);
        assert_eq!(
            crate::resolve::DISK_READS.with(|n| n.get()),
            0,
            "no file body was read"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_same_size_edit_that_keeps_the_file_time_is_read_again() {
        let before = "package a\nfun yy(x: Int) = 2\n";
        let (dir, u, v, s) = spell_project("same-time", before, true);
        assert_eq!(pass_u(&s, &dir, &u, "package a\nclass A\n"), 0);
        // V now uses A, with the same size and modification time on disk
        let was = crate::project::stamp(&std::fs::metadata(&v).unwrap());
        let time = was.1.unwrap();
        let after = "package a\nfun yy(x: A)   = 2\n";
        assert_eq!(after.len(), before.len());
        std::fs::write(&v, after).unwrap();
        let f = std::fs::File::options().write(true).open(&v).unwrap();
        f.set_modified(time).unwrap();
        drop(f);
        assert_eq!(std::fs::metadata(&v).unwrap().modified().unwrap(), time);
        // a disk whose change time did not move between the two writes cannot show the edit:
        // the explicit stamps of `a_stamp_that_differs_only_in_ctime_is_not_the_same_file` cover it
        if crate::project::stamp(&std::fs::metadata(&v).unwrap()) == was {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let found = pass_u(&s, &dir, &u, "package a\nclass A\n// 1\n");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(found, 1);
    }

    #[test]
    fn a_file_modified_just_now_is_not_trusted_to_be_unchanged_later() {
        let (dir, u, v, s) = spell_project("racy", "package a\nfun yy(x: Int) = 2\n", false);
        // V's time and the clock one second apart, however slow this machine is
        let t = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        let f = std::fs::File::options().write(true).open(&v).unwrap();
        f.set_modified(t).unwrap();
        drop(f);
        TEST_NOW.set(Some(t + Duration::from_secs(1)));
        assert_eq!(pass_u(&s, &dir, &u, "package a\nclass A\n"), 0);
        TEST_NOW.set(None);
        let kept = kept_spelling(&s, &v);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            kept, None,
            "its time may not move with the next same-size edit"
        );
    }

    /// The pass over the biggest files of a real project: time, and the longest the index's
    /// lock was held (what an edit could wait). `DROID_LITE_ACCURACY_PROJECT=<dir>`.
    #[test]
    #[ignore = "needs a real project"]
    fn file_pass_on_a_real_project() {
        let Ok(root) = std::env::var("DROID_LITE_ACCURACY_PROJECT") else {
            return;
        };
        let root = std::fs::canonicalize(root).unwrap();
        let p = crate::project::Project::open(&root);
        let files: Vec<PathBuf> = p
            .files
            .iter()
            .filter(|f| crate::project::is_code(f))
            .cloned()
            .collect();
        let index = Shared::default();
        index.set(crate::index::Index::build(&files));
        index.settle();
        let mut by_size: Vec<(u64, PathBuf)> = files
            .iter()
            .filter(|f| f.extension().is_some_and(|e| e == "kt"))
            .map(|f| (std::fs::metadata(f).map_or(0, |m| m.len()), f.clone()))
            .collect();
        by_size.sort();
        let state = State::new(index.clone(), None, Default::default());
        // what the editor does on its thread per request: copy the file list, look a name up
        let t = Instant::now();
        let copy: Vec<PathBuf> = files
            .iter()
            .filter(|f| crate::project::is_code(f))
            .cloned()
            .collect();
        eprintln!(
            "editor thread: request copy of {} paths {:?}",
            copy.len(),
            t.elapsed()
        );
        for (_, path) in by_size
            .iter()
            .rev()
            .take(3)
            .chain(by_size.iter().rev().skip(400).take(2))
        {
            let text: Arc<str> = Arc::from(std::fs::read_to_string(path).unwrap());
            let syms = crate::kotlin::scan_file(path, &text);
            let targets: Vec<((Option<String>, String), usize)> = syms
                .decls
                .iter()
                .map(|d| {
                    (
                        (d.container.as_deref().map(String::from), d.name.clone()),
                        d.offset,
                    )
                })
                .collect();
            LONGEST_LOCK.store(0, Ordering::Relaxed);
            let t = Instant::now();
            let r = file_pass(
                &state,
                path,
                1,
                text.clone(),
                HashMap::new(),
                &state.snapshot(&root, path),
                &root,
                &targets,
                &|| false,
            )
            .unwrap();
            eprintln!(
                "{} ({} KB, {} declarations): {:?}, {} names read, longest lock {} µs",
                path.file_name().unwrap().to_string_lossy(),
                text.len() / 1024,
                targets.len(),
                t.elapsed(),
                r.refs.len(),
                LONGEST_LOCK.load(Ordering::Relaxed)
            );
            let t = Instant::now();
            for o in (0..text.len()).step_by(97) {
                std::hint::black_box(r.at(o));
            }
            eprintln!(
                "  editor thread: {} lookups {:?}",
                text.len() / 97,
                t.elapsed()
            );
            // the same file again: from the kept result
            let t = Instant::now();
            file_pass(
                &state,
                path,
                1,
                text,
                HashMap::new(),
                &state.snapshot(&root, path),
                &root,
                &targets,
                &|| false,
            )
            .unwrap();
            eprintln!("  again: {:?}", t.elapsed());
        }
    }

    /// A project on disk whose files are old enough to be trusted, with its word index read.
    fn disk_project(name: &str, files: &[(&str, &str)]) -> (PathBuf, Shared, Arc<WordIndex>) {
        let dir =
            std::env::temp_dir().join(format!("droid-lite-xref-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut index = Index::default();
        let mut paths = Vec::new();
        for (p, t) in files {
            let p = dir.join(p);
            std::fs::write(&p, t).unwrap();
            let back = std::time::SystemTime::now() - Duration::from_secs(10);
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(back)
                .unwrap();
            index.update(&p, t);
            paths.push(p);
        }
        let shared = Shared::default();
        shared.set(index);
        shared.settle();
        let words = Arc::new(WordIndex::new(None, Arc::new(|| false)));
        words.open(&dir, paths);
        let t = Instant::now();
        while words.progress() != crate::words::Progress::Ready {
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "the word index is never ready"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        (dir, shared, words)
    }

    #[test]
    fn find_usages_of_a_java_setter_reads_the_files_that_spell_only_the_kotlin_property() {
        // edge cases 9 and 10: the word index must give the file that never spells the setter
        let prefs = "package a;\npublic interface Prefs {\n    String getAttempt();\n    void setAttempt(String v);\n}\n";
        let sync = "package a\nclass Sync(val prefs: Prefs) {\n    fun run() {\n        prefs.attempt = \"x\"\n        val a = prefs.attempt\n        prefs.attempt += \"y\"\n    }\n}\n";
        let (dir, shared, words) =
            disk_project("setter", &[("Prefs.java", prefs), ("Sync.kt", sync)]);
        let sync_path = dir.join("Sync.kt");
        assert_eq!(
            {
                let mut i = words.lock();
                let ids = i.words().ids_of(&["setAttempt".into()]);
                i.words()
                    .spells(&sync_path, &stamp(&sync_path).unwrap().0, &ids)
            },
            Some(false),
            "the index alone would skip Sync.kt"
        );
        let mut x = Xref::start_with(shared, None, words);
        let target = (dir.join("Prefs.java"), prefs.find("setAttempt").unwrap());
        let (tx, rx) = channel();
        x.find_usages("find", target, HashMap::new(), dir.clone(), move |f| {
            let _ = tx.send(f);
        });
        let found = rx.recv_timeout(Duration::from_secs(20)).unwrap();
        let got: Vec<(String, usize, Option<Access>)> = found
            .iter()
            .map(|f| {
                (
                    f.path.file_name().unwrap().to_string_lossy().into_owned(),
                    f.line,
                    f.access,
                )
            })
            .collect();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            got,
            [
                ("Prefs.java".to_string(), 4, None),
                ("Sync.kt".to_string(), 4, Some(Access::Write)),
                ("Sync.kt".to_string(), 6, Some(Access::Both)),
            ],
            "the declaration once, the write and the `+=`; the read is the getter's"
        );
    }

    /// The word index and Find usages on a real project, read-only:
    /// `DROID_LITE_BUDGET_PROJECT=<dir> DROID_LITE_BUDGET_FILE=<file under it>
    /// DROID_LITE_BUDGET_DECL=<name> DROID_LITE_BUDGET_CACHE=<existing folder, where the
    /// test makes and removes its own>`. Prints the first build,
    /// the reopen from the saved copy, the index size and each Find usages hit with its tag.
    #[test]
    #[ignore]
    fn usages_budget_on_a_real_project() {
        let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} is not set"));
        let root = PathBuf::from(var("DROID_LITE_BUDGET_PROJECT"));
        let file = root.join(var("DROID_LITE_BUDGET_FILE"));
        let decl = var("DROID_LITE_BUDGET_DECL");
        // a folder this test makes and removes: the variable names where to make it, never a
        // folder that may hold something else
        let cache = PathBuf::from(var("DROID_LITE_BUDGET_CACHE")).join(format!(
            "droid-lite-budget-{}",
            std::process::id()
        ));
        assert!(!cache.exists(), "{} exists already", cache.display());
        let t = Instant::now();
        let project = crate::project::Project::open(&root);
        let index = Index::build(&project.files);
        println!(
            "open and index: {:?} ({} files)",
            t.elapsed(),
            project.files.len()
        );
        let code: Vec<PathBuf> = project
            .files
            .iter()
            .filter(|f| crate::project::is_code(f))
            .cloned()
            .collect();
        let ready = |w: &WordIndex| {
            let t = Instant::now();
            while w.progress() != crate::words::Progress::Ready {
                assert!(t.elapsed() < Duration::from_secs(600), "the word index is never ready");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let first = Arc::new(WordIndex::new(Some(cache.clone()), Arc::new(|| false)));
        let hold = || crate::words::LONGEST_HOLD.swap(0, std::sync::atomic::Ordering::Relaxed);
        hold();
        let t = Instant::now();
        first.open(&root, code.clone());
        ready(&first);
        println!(
            "longest lock hold, first build and save: {:.1} ms",
            hold() as f64 / 1000.0
        );
        println!(
            "word index first build: {:?} ({} code files)",
            t.elapsed(),
            code.len()
        );
        let heap = first.lock().words().heap_bytes();
        drop(first);
        let saved: u64 = crate::words::saved_of(&cache, &root)
            .iter()
            .filter_map(|f| std::fs::metadata(f).ok())
            .map(|m| m.len())
            .sum();
        println!(
            "word index: {:.1} MB in memory, {:.1} MB saved",
            heap as f64 / 1e6,
            saved as f64 / 1e6
        );
        let words = Arc::new(WordIndex::new(Some(cache.clone()), Arc::new(|| false)));
        let t = Instant::now();
        words.open(&root, code.clone());
        ready(&words);
        println!(
            "word index reopen: {:?} (files read again: {})",
            t.elapsed(),
            words.lock().read
        );
        // a branch checkout that changes 500 files
        hold();
        let n = 500.min(code.len());
        let before = words.lock().read;
        let t = Instant::now();
        words.changed(code[..n].to_vec());
        while words.lock().read < before + n {
            assert!(t.elapsed() < Duration::from_secs(300), "the files are never read again");
            std::thread::sleep(Duration::from_millis(1));
        }
        println!(
            "{n} changed files read again: {:?}, longest lock hold {:.1} ms",
            t.elapsed(),
            hold() as f64 / 1000.0
        );
        let text = std::fs::read_to_string(&file).unwrap();
        let at = crate::kotlin::scan_file(&file, &text)
            .decls
            .iter()
            .find(|d| d.name == decl)
            .expect("no such declaration")
            .offset;
        let shared = Shared::default();
        shared.set(index);
        shared.settle();
        let mut x = Xref::start_with(shared, None, words);
        for round in ["first search after the restore", "repeated search"] {
            let (tx, rx) = channel();
            let t = Instant::now();
            x.find_usages(
                "find",
                (file.clone(), at),
                HashMap::new(),
                root.clone(),
                move |f| {
                    let _ = tx.send(f);
                },
            );
            let found = rx.recv_timeout(Duration::from_secs(600)).unwrap();
            println!(
                "find usages ({round}): {:?}, {} lines",
                t.elapsed(),
                found.len()
            );
            if round == "warm" {
                for f in &found {
                    let rel = f.path.strip_prefix(&root).unwrap_or(&f.path);
                    println!("  {:?} {}:{}  {}", f.access, rel.display(), f.line, f.text);
                }
            }
        }
        let _ = std::fs::remove_dir_all(&cache);
    }

    /// The uses of class `A` (declared in `A.kt` of `dir`) in `files`, by file name.
    fn uses_of_class_a(s: &State, texts: &Texts, dir: &Path, files: &[PathBuf]) -> Vec<String> {
        let a = dir.join("A.kt");
        let at = std::fs::read_to_string(&a)
            .unwrap()
            .find("class A")
            .unwrap()
            + 6;
        let mut found = Vec::new();
        uses_in_files(
            s,
            texts,
            &Cache::default(),
            &|| false,
            files,
            &[(a, at)],
            false,
            |f, _, _, _, _| found.push(f.file_name().unwrap().to_string_lossy().into_owned()),
        );
        found
    }

    #[test]
    fn a_file_read_ahead_before_it_changed_never_gives_the_index_old_words() {
        // review r2 m6: the index keeps words with the stamp they were read at
        let (dir, shared, words) = disk_project(
            "ahead",
            &[
                ("A.kt", "package a\nclass A\n"),
                ("V.kt", "package a\nfun yy(x: Int) = 2\n"),
            ],
        );
        let v = dir.join("V.kt");
        let files = vec![dir.join("A.kt"), v.clone()];
        let s = State::new(shared, None, words);
        let texts = Texts::new(HashMap::new());
        texts.read_ahead([v.as_path()]);
        std::fs::write(&v, "package a\nfun yy(x: A) = 2\n").unwrap();
        let back = std::time::SystemTime::now() - Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&v)
            .unwrap()
            .set_modified(back)
            .unwrap();
        let first = uses_of_class_a(&s, &texts, &dir, &files);
        let again = uses_of_class_a(&s, &Texts::new(HashMap::new()), &dir, &files);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(first, ["V.kt"], "the search reads the file as it is now");
        assert_eq!(again, ["V.kt"], "and the index did not keep its old words");
    }

    #[test]
    fn a_search_of_the_old_project_puts_nothing_in_the_new_ones_index() {
        // review r2 m4
        let (dir, shared, words) = disk_project("old-search", &[("A.kt", "package a\nclass A\n")]);
        let s = State::new(shared, None, words.clone());
        let project = words.project();
        words.open(&dir.join("other"), Vec::new());
        // the index thread swaps the words; wait for it
        let t = Instant::now();
        while words.progress() != crate::words::Progress::Ready && t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(words.progress(), crate::words::Progress::Ready);
        let v = dir.join("A.kt");
        let (st, trusted) = stamp(&v).unwrap();
        keep_words(&s, project, &v, st, trusted, "package a\nclass A\n");
        let kept = words.lock().words().stamp(&v).is_some();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!kept, "an old search's file is not put in");
    }

    #[test]
    fn a_search_does_not_wait_while_the_word_index_is_held() {
        // review r2 m2: a save or a chunk holding the index lock never stalls Find usages
        let (dir, shared, words) = disk_project(
            "held",
            &[
                ("A.kt", "package a\nclass A\n"),
                ("V.kt", "package a\nfun yy(x: A) = 2\n"),
            ],
        );
        let files = vec![dir.join("A.kt"), dir.join("V.kt")];
        let (tx, rx) = channel();
        let (release, released) = channel::<()>();
        let w = words.clone();
        // held until the search is back; the deadline only cleans up
        let holder = std::thread::spawn(move || {
            let g = w.lock();
            tx.send(()).unwrap();
            let _ = released.recv_timeout(Duration::from_secs(120));
            drop(g);
        });
        rx.recv().unwrap();
        let (done, back) = channel();
        let w2 = words.clone();
        let dir2 = dir.clone();
        let w3 = words.clone();
        std::thread::spawn(move || {
            let s = State::new(shared, None, w3);
            let found = uses_of_class_a(&s, &Texts::new(HashMap::new()), &dir2, &files);
            let _ = done.send((found, w2.status()));
        });
        let got = back.recv_timeout(Duration::from_secs(60));
        release.send(()).unwrap();
        holder.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let (found, status) = got.expect("the search came back while the words were held");
        assert_eq!(found, ["V.kt"]);
        assert_eq!(status, None);
    }

    #[test]
    fn a_search_puts_only_files_the_index_did_not_hold_as_they_are() {
        // review r3 minor 4: an indexed file whose stamp still matches is not put in again
        let (dir, shared, words) = disk_project(
            "puts",
            &[
                ("A.kt", "package a\nclass A\n"),
                ("V.kt", "package a\nfun yy(x: A) = 2\n"),
            ],
        );
        let files = vec![dir.join("A.kt"), dir.join("V.kt")];
        let s = State::new(shared, None, words.clone());
        let before = words.lock().words().puts;
        let found = uses_of_class_a(&s, &Texts::new(HashMap::new()), &dir, &files);
        let puts = words.lock().words().puts - before;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(found, ["V.kt"]);
        assert_eq!(puts, 0, "both files were already in, unchanged");
    }
}
