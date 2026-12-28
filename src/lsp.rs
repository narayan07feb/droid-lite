//! A small Language Server Protocol client for type-aware Kotlin completion and go-to-definition.
//! It starts JetBrains' `kotlin-lsp` (or fwcd's `kotlin-language-server`) when one is installed.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

/// One LSP text edit: start line, start col, end line, end col (UTF-16), new text.
pub type LspEdit = (u32, u32, u32, u32, String);
/// Edits per file from a WorkspaceEdit.
pub type WorkspaceEdits = Vec<(PathBuf, Vec<LspEdit>)>;

pub enum Event {
    Completion {
        /// The file, word start and cursor the answer belongs to, so a late answer can be ignored.
        path: PathBuf,
        at: usize,
        cursor: usize,
        items: Vec<(String, String, Option<String>)>,
    },
    /// The navigation number of the question, and the places.
    Definition(u64, Vec<(PathBuf, u32, u32)>),
    /// Text edits per file from a rename: (start line, start col, end line, end col, new text).
    /// Empty when the server failed or refused.
    Rename(WorkspaceEdits),
    /// Every reference to a symbol: (file, line, UTF-16 column).
    References(Vec<(PathBuf, u32, u32)>),
    Diagnostics(PathBuf, Vec<(u32, u32, u8, String)>),
    /// The Gradle sync failed, so the server may know no module and answer with nothing.
    /// `limited`: no one-variant sync of this server has worked yet, so the limit may be the reason.
    SyncFailed { limited: bool },
    /// The server process ended by itself. `reason`: its last plain line of output (for example
    /// "This build of kotlin-server has expired"), empty when it printed none.
    Exited { code: Option<i32>, reason: String },
}

/// What the server printed outside the protocol: the reason when it ends by itself.
#[derive(Default)]
struct Said {
    /// The newest line, and the newest that is not part of a stack trace (those start with white
    /// space): a long trace cannot push the exception line out.
    last: String,
    plain: String,
    /// The readers of stderr (0) and stdout (1) that reached the end: nothing more comes from them.
    ended: [bool; 2],
}

/// Marks a reader thread's end, however it returns, and wakes the window: `poll` reports the exit.
struct AtEnd(Arc<Mutex<Said>>, egui::Context, usize);

impl Drop for AtEnd {
    fn drop(&mut self) {
        self.0.lock().unwrap().ended[self.2] = true;
        self.1.request_repaint();
    }
}

impl Said {
    fn add(&mut self, line: &str) {
        let line = line.trim_end();
        if line.trim().is_empty() {
            return;
        }
        self.last = line.trim_start().chars().take(200).collect();
        if !line.starts_with(char::is_whitespace) {
            self.plain.clone_from(&self.last);
        }
    }

    /// The last line that is not part of a stack trace; the last line when there is no other.
    fn reason(&self) -> String {
        if self.plain.is_empty() { self.last.clone() } else { self.plain.clone() }
    }
}

/// Limits kotlin-lsp's Gradle sync to one build variant (what it does is written in the file).
const ONE_VARIANT: &str = include_str!("one_variant.gradle");

/// The two files one server gets that script in. At the start of a sync kotlin-lsp takes those that
/// exist, and it deletes them as the sync ends (Kotlin/kotlin-lsp#252). It syncs again when a build
/// file changes, at once when one waits for the running sync. So the next file is written while the
/// first is in use: a sync that finds none builds every variant.
struct Scripts {
    files: [PathBuf; 2],
    /// A sync has started, and Gradle has not printed anything yet.
    starting: bool,
    /// Held while the files are in use: a second window on this project must not touch them.
    lock: std::fs::File,
}

impl Scripts {
    /// None when the path cannot be handed over (kotlin-lsp splits the list at commas) or another
    /// window has the project: its server is the only one that can run.
    fn new(dir: &Path, root: &Path) -> Option<Scripts> {
        if dir.to_str()?.contains([',', '"']) {
            return None;
        }
        std::fs::create_dir_all(dir).ok()?;
        let key = crate::words::project_key(root);
        let lock = std::fs::File::create(dir.join(format!("one-variant-{key}.lock"))).ok()?;
        lock.try_lock().ok()?;
        let files = ["a", "b"].map(|n| dir.join(format!("one-variant-{key}-{n}.gradle")));
        let s = Scripts { files, starting: false, lock };
        s.remove(); // left by a crash
        s.write_missing();
        Some(s)
    }

    /// Reads each message of the server to keep a script ready for its next sync.
    fn saw(&mut self, msg: &Value) {
        let log = msg["method"] == "intellij/importLog";
        if log && msg["params"]["started"] == true {
            self.starting = true;
            return;
        }
        // Gradle prints, so the server has taken its files: the one it did not find is the next
        let next = log && std::mem::take(&mut self.starting);
        let missing = self.files.iter().filter(|f| !f.exists()).count();
        if missing == 2 || next {
            self.write_missing();
        }
    }

    /// Writes one file that is not there, in one step: a sync may be about to read it.
    fn write_missing(&self) {
        if let Some(f) = self.files.iter().find(|f| !f.exists()) {
            let tmp = f.with_extension("tmp");
            let _ = std::fs::write(&tmp, ONE_VARIANT).and_then(|()| std::fs::rename(&tmp, f));
        }
    }

    fn remove(&self) {
        for f in &self.files {
            let _ = std::fs::remove_file(f);
        }
    }
}

impl Drop for Scripts {
    fn drop(&mut self) {
        self.remove();
        // closing is not enough: a process being started right now has a copy of the open file
        let _ = self.lock.unlock();
    }
}

#[derive(Clone)]
enum Pending {
    Init,
    Completion(PathBuf, usize, usize),
    /// The navigation number it was asked under (an answer for an older one is dropped).
    Definition(u64),
    Rename,
    References,
}

pub struct Lsp {
    pub name: String,
    pub ready: bool,
    /// Shared with the thread that watches for its end.
    child: Arc<Mutex<Child>>,
    /// Messages for the server's stdin: a writer thread sends them, so a server slow to read
    /// never stops the window thread.
    out: Sender<Vec<u8>>,
    /// Bytes handed to the writer thread and not yet written.
    backlog: Arc<AtomicUsize>,
    /// A write failed: the server is gone, nothing more is sent and nothing is behind.
    dead: Arc<AtomicBool>,
    rx: Receiver<Value>,
    next_id: i64,
    pending: HashMap<i64, Pending>,
    versions: HashMap<PathBuf, i32>,
    queued: Vec<Value>,
    /// The newest text of each file changed while the server was busy: one copy per file,
    /// sent when it catches up (`poll`).
    held: HashMap<PathBuf, String>,
    /// Disk changes reported while the server was busy, one entry per file (the latest kind).
    held_disk: HashMap<PathBuf, u8>,
    /// A hash of the text last sent per file: the same text is not sent twice.
    sent: HashMap<PathBuf, u64>,
    /// The scripts that limit the sync to one variant; None when it is not limited.
    one_variant: Arc<Mutex<Option<Scripts>>>,
    /// A sync of this server worked.
    synced: bool,
    said: Arc<Mutex<Said>>,
    wake: egui::Context,
    /// The process ended by itself, since when; `poll` has reported it (true).
    ended: Option<(std::process::ExitStatus, std::time::Instant, bool)>,
}

fn text_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Finds a Kotlin language server: `$DROID_LITE_LSP`, then `kotlin-lsp`, then `kotlin-language-server`.
pub fn find_server() -> Option<(PathBuf, Vec<String>)> {
    if let Ok(cmd) = std::env::var("DROID_LITE_LSP") {
        let mut parts = cmd.split_whitespace().map(String::from);
        return parts.next().map(|p| (PathBuf::from(p), parts.collect()));
    }
    let path = std::env::var("PATH").unwrap_or_default();
    let dirs = path
        .split(':')
        .map(PathBuf::from)
        .chain(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from))
        // the manual kotlin-lsp install lives here; apps opened from Finder lack the shell PATH
        .chain(std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/bin")));
    let dirs: Vec<PathBuf> = dirs.collect();
    for (bin, args) in [
        ("kotlin-lsp", vec!["--stdio".to_string()]),
        ("kotlin-language-server", vec![]),
    ] {
        if let Some(p) = dirs.iter().map(|d| d.join(bin)).find(|p| p.is_file()) {
            return Some((p, args));
        }
    }
    None
}

pub fn uri(path: &Path) -> String {
    format!("file://{}", path.to_string_lossy().replace(' ', "%20"))
}

fn path_of(uri: &str) -> PathBuf {
    PathBuf::from(uri.trim_start_matches("file://").replace("%20", " "))
}

impl Lsp {
    /// `variant`: the one build variant to sync; None syncs them all.
    pub fn start(root: &Path, ctx: egui::Context, heap: &str, variant: Option<&str>) -> Option<Lsp> {
        let (bin, args) = find_server()?;
        let heap = std::env::var("DROID_LITE_LSP_HEAP").unwrap_or_else(|_| heap.to_string());
        let mut cmd = Command::new(&bin);
        // every JVM reads JAVA_TOOL_OPTIONS, so this caps kotlin-lsp whatever its launcher does
        let mut jvm = format!("-Xmx{heap}");
        let scripts = variant.and_then(|v| {
            let s = Scripts::new(&crate::words::cache_dir()?.with_file_name("kotlin-lsp"), root)?;
            let [a, b] = s.files.each_ref().map(|f| f.display());
            // quoted: the JVM splits this variable at spaces
            jvm += &format!(" \"-Dcom.jetbrains.ls.imports.gradle.init.scripts={a},{b}\"");
            cmd.env("LSP_ANDROID_VARIANT", v);
            Some(s)
        });
        let mut child = cmd
            .args(&args)
            .env("JAVA_TOOL_OPTIONS", jvm)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;
        // read to the end always: a full pipe would stop the server. Kept: its last lines.
        // A child of the server that keeps stderr open (a Gradle daemon) keeps this thread until
        // that child ends, also after the Lsp is dropped.
        let said = Arc::new(Mutex::new(Said::default()));
        let err = child.stderr.take()?;
        let at_end = AtEnd(said.clone(), ctx.clone(), 0);
        std::thread::spawn(move || {
            let mut r = BufReader::new(err);
            let mut line = Vec::new();
            let mut rest = false; // the rest of a line longer than one read: its start is kept
            // 4 KiB at most per read: output without a line end cannot grow the buffer
            while r.by_ref().take(4096).read_until(b'\n', &mut line).unwrap_or(0) > 0 {
                if !rest {
                    let text = String::from_utf8_lossy(&line); // not under the lock
                    at_end.0.lock().unwrap().add(&text);
                }
                rest = !line.ends_with(b"\n");
                line.clear();
            }
        });
        let plain = AtEnd(said.clone(), ctx.clone(), 1);
        let wake_poll = ctx.clone();
        let one_variant = Arc::new(Mutex::new(scripts));
        let scripts = one_variant.clone();
        let mut stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;
        let (out, to_write) = channel::<Vec<u8>>();
        let backlog = Arc::new(AtomicUsize::new(0));
        let left = backlog.clone();
        let dead = Arc::new(AtomicBool::new(false));
        let gone = dead.clone();
        let wake = ctx.clone();
        std::thread::spawn(move || {
            // ends when the Lsp is dropped (channel closed) or the server is gone (write fails)
            for m in to_write {
                if stdin.write_all(&m).and_then(|_| stdin.flush()).is_err() {
                    gone.store(true, Ordering::Relaxed);
                    return;
                }
                // caught up: the window sends what it held meanwhile (`poll`)
                if left.fetch_sub(m.len(), Ordering::Relaxed) == m.len() {
                    wake.request_repaint();
                }
            }
        });
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut r = BufReader::new(stdout);
            let mut rest = false; // as for stderr: 4 KiB at most per read, a longer line keeps its start
            loop {
                let mut len = 0usize;
                loop {
                    // bytes: a line that is not UTF-8 must not end the reader
                    let mut line = Vec::new();
                    if r.by_ref().take(4096).read_until(b'\n', &mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    if std::mem::replace(&mut rest, !line.ends_with(b"\n")) {
                        continue;
                    }
                    let raw = String::from_utf8_lossy(&line);
                    let line = raw.trim();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(v) = line.strip_prefix("Content-Length:") {
                        len = v.trim().parse().unwrap_or(0);
                    } else if !line.starts_with("Content-Type:") {
                        // not the protocol: a message for people (untrimmed: a stack frame is known by its indent)
                        plain.0.lock().unwrap().add(&raw);
                    }
                }
                let mut buf = vec![0; len];
                if r.read_exact(&mut buf).is_err() {
                    return;
                }
                if let Ok(v) = serde_json::from_slice::<Value>(&buf) {
                    if let Some(s) = scripts.lock().unwrap().as_mut() {
                        s.saw(&v);
                    }
                    if tx.send(v).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            }
        });
        // The end of the process is seen here, not at the end of its output: a child of the server
        // can keep both pipes open. Ends with the Lsp (300 ms later at most).
        let child = Arc::new(Mutex::new(child));
        let (watch, wake) = (Arc::downgrade(&child), wake_poll.clone());
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(300));
                let Some(child) = watch.upgrade() else { return };
                if !matches!(child.lock().unwrap().try_wait(), Ok(None)) {
                    wake.request_repaint(); // `poll` reports it
                    return;
                }
            }
        });
        let name = bin
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut lsp = Lsp {
            name,
            ready: false,
            child,
            out,
            backlog,
            dead,
            rx,
            next_id: 1,
            pending: HashMap::new(),
            versions: HashMap::new(),
            queued: Vec::new(),
            held: HashMap::new(),
            held_disk: HashMap::new(),
            sent: HashMap::new(),
            one_variant,
            synced: false,
            said,
            wake: wake_poll,
            ended: None,
        };
        let params = json!({
            "processId": std::process::id(),
            "rootUri": uri(root),
            "workspaceFolders": [{ "uri": uri(root), "name": root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() }],
            "capabilities": {
                "textDocument": {
                    "completion": { "completionItem": { "snippetSupport": false, "documentationFormat": ["plaintext"] } },
                    "definition": {},
                    "publishDiagnostics": {},
                    "synchronization": { "didSave": true }
                },
                "workspace": { "workspaceFolders": true }
            }
        });
        lsp.request("initialize", params, Pending::Init, true);
        Some(lsp)
    }

    fn write(&mut self, msg: &Value) {
        if self.dead.load(Ordering::Relaxed) {
            return;
        }
        let body = msg.to_string();
        let bytes = format!("Content-Length: {}\r\n\r\n{}", body.len(), body).into_bytes();
        let n = bytes.len();
        self.backlog.fetch_add(n, Ordering::Relaxed);
        if self.out.send(bytes).is_err() {
            self.backlog.fetch_sub(n, Ordering::Relaxed);
        }
    }

    /// The server is behind on reading (over 1 MB queued, e.g. kotlin-lsp busy indexing): typing
    /// skips it until it catches up, and the typing pause sends the text then.
    pub fn busy(&self) -> bool {
        !self.dead.load(Ordering::Relaxed) && self.backlog.load(Ordering::Relaxed) > 1 << 20
    }

    #[cfg(test)]
    pub fn held_files(&self) -> usize {
        self.held.len()
    }

    fn send(&mut self, msg: Value, now: bool) {
        if self.ready || now {
            self.write(&msg);
        } else {
            // a server that never finishes starting must not make this grow forever
            if self.queued.len() >= 500 {
                self.queued.remove(0);
            }
            self.queued.push(msg);
        }
    }

    fn request(&mut self, method: &str, params: Value, kind: Pending, now: bool) {
        if self.dead.load(Ordering::Relaxed) {
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(id, kind);
        self.send(
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
            now,
        );
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(
            json!({ "jsonrpc": "2.0", "method": method, "params": params }),
            false,
        );
    }

    pub fn did_open(&mut self, path: &Path, text: &str) {
        self.versions.insert(path.to_path_buf(), 1);
        self.sent.insert(path.to_path_buf(), text_hash(text));
        self.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(path), "languageId": language(path), "version": 1, "text": text } }));
    }

    pub fn did_change(&mut self, path: &Path, text: &str) {
        if self.busy() {
            self.held.insert(path.to_path_buf(), text.to_string());
            return;
        }
        self.held.remove(path);
        self.send_change(path, text);
    }

    /// Before anything about `path` (a request, a save): its held text goes first, busy or not,
    /// so the server never answers for text older than the editor's.
    fn sync(&mut self, path: &Path) {
        if let Some(t) = self.held.remove(path) {
            self.send_change(path, &t);
        }
    }

    fn send_change(&mut self, path: &Path, text: &str) {
        if self.dead.load(Ordering::Relaxed) {
            return;
        }
        // the keystroke and the typing pause often send the same text
        let h = text_hash(text);
        if self.sent.insert(path.to_path_buf(), h) == Some(h) {
            return;
        }
        let v = self.versions.entry(path.to_path_buf()).or_insert(1);
        *v += 1;
        let v = *v;
        self.notify("textDocument/didChange", json!({ "textDocument": { "uri": uri(path), "version": v }, "contentChanges": [{ "text": text }] }));
    }

    pub fn did_close(&mut self, path: &Path) {
        self.held.remove(path);
        self.sent.remove(path);
        if self.versions.remove(path).is_some() {
            self.notify(
                "textDocument/didClose",
                json!({ "textDocument": { "uri": uri(path) } }),
            );
        }
    }

    pub fn did_save(&mut self, path: &Path) {
        self.sync(path);
        self.notify(
            "textDocument/didSave",
            json!({ "textDocument": { "uri": uri(path) } }),
        );
    }

    /// Files created (1), changed (2) or deleted (3) on disk, so the server's own index does not
    /// keep answering with files that are gone.
    /// An empty `changes` sends what was held while the server was busy.
    pub fn files_changed(&mut self, changes: &[(PathBuf, u8)]) {
        if changes.is_empty() && self.held_disk.is_empty() {
            return;
        }
        if self.busy() {
            // a Gradle build touching thousands of files must not queue a message per batch
            for (p, kind) in changes {
                self.held_disk.insert(p.clone(), *kind);
            }
            return;
        }
        // anything held goes first; a new change wins for the same file
        let mut held = std::mem::take(&mut self.held_disk);
        for (p, _) in changes {
            held.remove(p);
        }
        let mut all: Vec<(PathBuf, u8)> = held.into_iter().collect();
        all.extend_from_slice(changes);
        self.send_files_changed(&all);
    }

    fn send_files_changed(&mut self, changes: &[(PathBuf, u8)]) {
        let changes: Vec<Value> = changes
            .iter()
            .map(|(p, kind)| json!({ "uri": uri(p), "type": kind }))
            .collect();
        self.notify(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": changes }),
        );
    }

    /// `at` (the word start) and `cursor` are byte offsets the answer belongs to, so a late
    /// answer can be ignored.
    pub fn completion(&mut self, path: &Path, line: u32, col: u32, at: usize, cursor: usize) {
        self.sync(path);
        self.request("textDocument/completion", json!({ "textDocument": { "uri": uri(path) }, "position": { "line": line, "character": col } }), Pending::Completion(path.to_path_buf(), at, cursor), false);
    }

    /// Before a request whose answer reaches other files (definition, rename, references): every
    /// held text goes first, so no file's positions are for older text.
    fn sync_all(&mut self) {
        for (p, t) in std::mem::take(&mut self.held) {
            self.send_change(&p, &t);
        }
        let disk: Vec<(PathBuf, u8)> = std::mem::take(&mut self.held_disk).into_iter().collect();
        if !disk.is_empty() {
            self.send_files_changed(&disk);
        }
    }

    pub fn definition(&mut self, path: &Path, line: u32, col: u32, nav: u64) {
        self.sync_all();
        self.request("textDocument/definition", json!({ "textDocument": { "uri": uri(path) }, "position": { "line": line, "character": col } }), Pending::Definition(nav), false);
    }

    pub fn rename(&mut self, path: &Path, line: u32, col: u32, new_name: &str) {
        self.sync_all();
        self.request("textDocument/rename", json!({ "textDocument": { "uri": uri(path) }, "position": { "line": line, "character": col }, "newName": new_name }), Pending::Rename, false);
    }

    pub fn references(&mut self, path: &Path, line: u32, col: u32) {
        self.sync_all();
        self.request(
            "textDocument/references",
            json!({ "textDocument": { "uri": uri(path) }, "position": { "line": line, "character": col }, "context": { "includeDeclaration": true } }),
            Pending::References,
            false,
        );
    }

    /// The server ended by itself: reported once, when its last output is read (or 1 s later).
    fn ended_event(&mut self) -> Option<Event> {
        if self.ended.is_none()
            && let Ok(Some(status)) = self.child.lock().unwrap().try_wait()
        {
            self.ended = Some((status, std::time::Instant::now(), false));
        }
        let (status, since, told) = self.ended.as_mut()?;
        let said = self.said.lock().unwrap();
        if *told {
            return None;
        }
        // a child of the server (a Gradle daemon) can hold a stream open: wait 1 s at most
        if said.ended != [true; 2] && since.elapsed() < std::time::Duration::from_secs(1) {
            self.wake.request_repaint_after(std::time::Duration::from_millis(200));
            return None;
        }
        *told = true;
        Some(Event::Exited { code: status.code(), reason: said.reason() })
    }

    pub fn poll(&mut self) -> Vec<Event> {
        // asked before the answers are taken: all that the ended reader sent is in `rx` by now
        let ended = self.ended_event();
        if !self.busy() {
            for (p, t) in std::mem::take(&mut self.held) {
                self.did_change(&p, &t);
            }
            self.files_changed(&[]);
        }
        let mut out = Vec::new();
        while let Ok(msg) = self.rx.try_recv() {
            if let Some(id) = msg.get("id").and_then(Value::as_i64)
                && msg.get("method").is_none()
            {
                let result = msg.get("result").cloned().unwrap_or(Value::Null);
                match self.pending.remove(&id) {
                    Some(Pending::Init) => {
                        self.ready = true;
                        self.write(
                            &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
                        );
                        for m in std::mem::take(&mut self.queued) {
                            self.write(&m);
                        }
                    }
                    Some(Pending::Completion(path, at, cursor)) => {
                        let list = result.get("items").cloned().unwrap_or(result);
                        let items = list
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|i| {
                                        let label = i.get("label")?.as_str()?.to_string();
                                        let detail = i
                                            .get("detail")
                                            .and_then(Value::as_str)
                                            .unwrap_or("")
                                            .to_string();
                                        let new_text = i.pointer("/textEdit/newText");
                                        // kotlin-lsp sends an empty newText and applies the entry
                                        // with its own command, which we do not run: the bare name
                                        // then; an entry without one is left out. Else as before
                                        let insert = match new_text.and_then(Value::as_str) {
                                            Some("") => Some(bare_name(&label)?),
                                            _ => new_text
                                                .or(i.get("insertText"))
                                                .and_then(Value::as_str)
                                                .map(String::from),
                                        };
                                        Some((label, detail, insert))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        out.push(Event::Completion { path, at, cursor, items });
                    }
                    Some(Pending::Definition(nav)) => out.push(Event::Definition(nav, locations(&result))),
                    Some(Pending::Rename) => out.push(Event::Rename(workspace_edits(&result))),
                    Some(Pending::References) => out.push(Event::References(locations(&result))),
                    None => {}
                }
            } else if msg.get("method").and_then(Value::as_str)
                == Some("textDocument/publishDiagnostics")
            {
                let p = &msg["params"];
                let diags = p["diagnostics"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|d| {
                                (
                                    d.pointer("/range/start/line")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(0) as u32,
                                    d.pointer("/range/start/character")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(0) as u32,
                                    d.get("severity").and_then(Value::as_u64).unwrap_or(1) as u8,
                                    d.get("message")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string(),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                out.push(Event::Diagnostics(
                    path_of(p["uri"].as_str().unwrap_or("")),
                    diags,
                ));
            } else if msg["method"] == "intellij/workspaceImportState" {
                // sent as each sync ends; a cancelled one (a newer change) has no folders
                for folder in msg["params"]["folders"].as_array().into_iter().flatten() {
                    if folder["status"] == "SUCCESS" {
                        self.synced = true;
                    } else if folder["status"] == "FAILED" {
                        let limited = !self.synced && self.one_variant.lock().unwrap().is_some();
                        out.push(Event::SyncFailed { limited });
                    }
                }
            } else if let (Some(id), Some(_)) = (msg.get("id"), msg.get("method")) {
                // server-to-client request (e.g. workspace/configuration): answer with null
                let id = id.clone();
                self.write(&json!({ "jsonrpc": "2.0", "id": id, "result": Value::Null }));
            }
        }
        out.extend(ended); // last: the answers before it still count
        out
    }
}

impl Drop for Lsp {
    fn drop(&mut self) {
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait(); // reap it, so no zombie process stays behind
        self.one_variant.lock().unwrap().take(); // the reader thread has it too
    }
}

/// Start positions of a Location, Location[] or LocationLink[] result.
fn locations(v: &Value) -> Vec<(PathBuf, u32, u32)> {
    let list = match v {
        Value::Array(a) => a.clone(),
        Value::Null => vec![],
        v => vec![v.clone()],
    };
    list.iter()
        .filter_map(|l| {
            let u = l.get("uri").or(l.get("targetUri"))?.as_str()?;
            let r = l.get("range").or(l.get("targetSelectionRange"))?;
            Some((
                path_of(u),
                r.pointer("/start/line")?.as_u64()? as u32,
                r.pointer("/start/character")?.as_u64()? as u32,
            ))
        })
        .collect()
}

/// Reads a WorkspaceEdit in either form: `changes` (uri → edits) or `documentChanges`.
fn workspace_edits(v: &Value) -> WorkspaceEdits {
    let edit = |e: &Value| {
        let n = |p: &str| e.pointer(p).and_then(Value::as_u64).map(|x| x as u32);
        Some((
            n("/range/start/line")?,
            n("/range/start/character")?,
            n("/range/end/line")?,
            n("/range/end/character")?,
            e.get("newText")?.as_str()?.to_string(),
        ))
    };
    let mut out = Vec::new();
    if let Some(map) = v.get("changes").and_then(Value::as_object) {
        for (u, edits) in map {
            out.push((
                path_of(u),
                edits
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(edit)
                    .collect(),
            ));
        }
    }
    for dc in v
        .get("documentChanges")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let (Some(u), Some(edits)) = (
            dc.pointer("/textDocument/uri").and_then(Value::as_str),
            dc.get("edits").and_then(Value::as_array),
        ) {
            out.push((path_of(u), edits.iter().filter_map(edit).collect()));
        }
    }
    out
}

fn language(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("java") => "java",
        _ => "kotlin",
    }
}

/// Byte offset to LSP (line, UTF-16 column).
pub fn position(text: &str, offset: usize) -> (u32, u32) {
    let before = &text[..offset.min(text.len())];
    let line = before.matches('\n').count() as u32;
    let start = before.rfind('\n').map_or(0, |i| i + 1);
    (line, before[start..].encode_utf16().count() as u32)
}

/// LSP (line, UTF-16 column) to byte offset.
pub fn offset(text: &str, line: u32, col: u32) -> usize {
    let start: usize = text
        .split_inclusive('\n')
        .take(line as usize)
        .map(str::len)
        .sum();
    let mut units = 0;
    for (i, c) in text[start..].char_indices() {
        if units >= col as usize || c == '\n' {
            return start + i;
        }
        units += c.len_utf16();
    }
    text.len()
}

/// The name a completion label starts with: its leading identifier characters (`load` of
/// `load(x: Int)`, `List` of `List<T>`). None when it does not start with a letter or `_`: a
/// backticked name (`` `is valid` ``) is left out, as the editor replaces only the identifier part
/// of the typed word and would double a typed backtick.
fn bare_name(label: &str) -> Option<String> {
    let end = label
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(label.len());
    let name = &label[..end];
    name.chars()
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_')
        .then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_name_is_the_label_s_leading_identifier() {
        let cases = [
            ("load(x: Int)", Some("load")),
            ("List<T>", Some("List")),
            ("UseCall<T>(x: T)", Some("UseCall")),
            ("`Use case`(x: Int)", None),
            ("123abc()", None),
            ("_hidden", Some("_hidden")),
            ("plain", Some("plain")),
            ("", None),
            (" (com.demo)", None),
            ("`open", None),
            ("``", None),
        ];
        for (label, want) in cases {
            assert_eq!(bare_name(label).as_deref(), want, "{label:?}");
        }
    }

    #[test]
    fn the_reason_of_an_exit_is_the_last_line_that_is_not_a_stack_trace() {
        let mut said = Said::default();
        assert_eq!(said.reason(), "", "nothing printed");
        said.add("starting\n");
        said.add("  \n");
        said.add("Exception in thread \"main\" java.lang.IllegalStateException: This build of kotlin-server has expired\n");
        said.add("\tat com.jetbrains.ls.Main.main(Main.kt:12)\n");
        said.add("\tat java.base/java.lang.Thread.run(Thread.java:1583)\n");
        assert_eq!(
            said.reason(),
            "Exception in thread \"main\" java.lang.IllegalStateException: This build of kotlin-server has expired"
        );
        // a trace of any length does not push the exception line out
        for i in 0..30 {
            said.add(&format!("\tat a.b.C.d(C.kt:{i})"));
        }
        assert!(said.reason().ends_with("has expired"));
        // a line is cut at 200 characters
        said.add(&format!("line 29 {}", "x".repeat(300)));
        assert!(said.reason().starts_with("line 29 ") && said.reason().chars().count() == 200);
        // a trace alone still gives a line
        let mut trace = Said::default();
        trace.add("\tat a.b.C.d(C.kt:1)");
        assert_eq!(trace.reason(), "at a.b.C.d(C.kt:1)");
    }

    #[test]
    fn reads_both_workspace_edit_forms() {
        let a = json!({ "changes": { "file:///a.kt": [{ "range": { "start": { "line": 1, "character": 2 }, "end": { "line": 1, "character": 5 } }, "newText": "b" }] } });
        assert_eq!(
            workspace_edits(&a),
            vec![(PathBuf::from("/a.kt"), vec![(1, 2, 1, 5, "b".to_string())])]
        );
        let d = json!({ "documentChanges": [{ "textDocument": { "uri": "file:///x%20y.kt", "version": 3 }, "edits": [{ "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }, "newText": "Z" }] }] });
        assert_eq!(workspace_edits(&d)[0].0, PathBuf::from("/x y.kt"));
        assert!(workspace_edits(&Value::Null).is_empty());
    }

    #[test]
    fn a_second_window_leaves_the_scripts_of_the_first_alone() {
        let dir = std::env::temp_dir().join(format!("droid-lite scripts-{}", std::process::id()));
        let new = |root: &str| Scripts::new(&dir, Path::new(root));
        let files = new("/p").unwrap().files.clone();
        std::fs::write(&files[1], "left by a crash").unwrap();

        let first = new("/p").unwrap();
        assert!(new("/p").is_none() && new("/other").is_some());
        assert_eq!(std::fs::read_to_string(&files[0]).unwrap(), ONE_VARIANT);
        assert!(!files[1].exists());
        drop(first);
        assert!(!files[0].exists(), "the scripts go with their server");
        assert!(new("/p").is_some(), "and the lock");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn positions_round_trip_with_utf16() {
        let t = "ab\nc😀d\n";
        assert_eq!(position(t, 4 + 4), (1, 3));
        assert_eq!(offset(t, 1, 3), 8);
        assert_eq!(offset(t, 0, 99), 2);
    }
}
