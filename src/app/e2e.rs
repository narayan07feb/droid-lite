//! End-to-end tests: the real `App` driven through egui_kittest with key presses and clicks,
//! on a fixture Android project with git history, a fake `gradlew` and a fake Kotlin LSP.
//! Run with `cargo test e2e -- --test-threads=1`.

use super::*;
use crate::icons as ic;
use egui::{Event, Key, Modifiers};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// Tests share env vars (DROID_LITE_LSP) and the file watcher, so they run one at a time.
pub(super) static SERIAL: Mutex<()> = Mutex::new(());

const USER_KT: &str = "package com.demo.data\n\ndata class User(val name: String, var age: Int)\n\nclass UserRepository {\n    fun load(): List<User> = emptyList()\n}\n";
const CARD_KT: &str = "package com.demo.ui\n\nimport com.demo.data.User\n\n@Composable\nfun UserCard(user: User, modifier: Modifier) {\n    val count = mutableStateOf(0)\n    Column(modifier) {\n        Text(user.name)\n    }\n}\n\n@Preview\n@Composable\nprivate fun UserCardPreview() {\n    UserCard(User(\"a\", 1), Modifier)\n}\n";

/// Points the settings folder at a fresh temp folder for a unit test (serialised with the e2e
/// tests): one of its own, so work a test left running never touches the next test's.
pub(super) fn config_guard() -> MutexGuard<'static, ()> {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let lock = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("droid-lite-cfg-unit-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // SAFETY: the SERIAL lock is held, so no other test reads the environment meanwhile.
    unsafe { std::env::set_var("DROID_LITE_CONFIG_DIR", &dir) };
    unsafe { std::env::set_var("DROID_LITE_UNSAVED_DIR", dir.join("unsaved")) };
    lock
}

struct Fixture {
    root: PathBuf,
    config: PathBuf,
    _lock: MutexGuard<'static, ()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
        let _ = std::fs::remove_dir_all(&self.config);
        crate::theme::set_light(false);
        crate::theme::set_font_size(13.0);
    }
}

impl Fixture {
    fn new(name: &str) -> Fixture {
        Self::create(name, true)
    }

    fn create(name: &str, with_git: bool) -> Fixture {
        let lock = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root =
            std::env::temp_dir().join(format!("droid-lite-e2e-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let write = |rel: &str, text: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        write(
            "settings.gradle.kts",
            "rootProject.name = \"Demo\"\ninclude(\":app\")\n",
        );
        write("build.gradle.kts", "");
        write(
            "app/build.gradle.kts",
            "plugins { id(\"com.android.application\"); id(\"app.cash.paparazzi\") }\n",
        );
        write("app/src/main/java/com/demo/data/User.kt", USER_KT);
        write("app/src/main/java/com/demo/ui/UserCard.kt", CARD_KT);
        let png = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icon-256.png");
        write(
            "gradlew",
            &format!(
                "#!/bin/sh\necho \"> Task $1\"\ncase \"$1\" in\n  *recordPaparazziDebug) mkdir -p app/src/test/snapshots/images && cp '{}' app/src/test/snapshots/images/com.demo.ui_UserCardKt_UserCardPreview.png; echo 'BUILD SUCCESSFUL';;\n  *compileDebugKotlin) echo \"w: file://$PWD/app/src/main/java/com/demo/ui/UserCard.kt:6:18 Parameter 'user' is never used\"; echo \"e: file://$PWD/app/src/main/java/com/demo/data/User.kt:3:40 Unresolved reference 'Intt'.\"; echo 'BUILD FAILED'; exit 1;;\n  *failingTask) echo \"e: file://$PWD/app/src/main/java/com/demo/ui/UserCard.kt:7:9 Unresolved reference 'oops'.\"; echo 'BUILD FAILED'; exit 1;;\n  *installDebug) echo \"install on $ANDROID_SERIAL\"; echo 'BUILD SUCCESSFUL';;\n  *) echo 'BUILD SUCCESSFUL';;\nesac\n",
                png.display()
            ),
        );
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(&root)
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success(),
                "git {args:?}"
            )
        };
        std::process::Command::new("chmod")
            .arg("+x")
            .arg(root.join("gradlew"))
            .status()
            .unwrap();
        if with_git {
            git(&["init", "-q"]);
            git(&["config", "commit.gpgsign", "false"]);
            git(&["config", "user.name", "Test Author"]);
            git(&["config", "user.email", "test@example.com"]);
            git(&["add", "."]);
            git(&["commit", "-q", "-m", "Initial commit"]);
        }
        let root = root.canonicalize().unwrap();
        // every fixture gets its own settings folder (sessions, history, settings.json)
        let config =
            std::env::temp_dir().join(format!("droid-lite-cfg-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&config);
        // SAFETY: the SERIAL lock is held, so no other test reads the environment meanwhile.
        unsafe { std::env::set_var("DROID_LITE_CONFIG_DIR", &config) };
        // and its own crash backup folder, never ~/Library/Application Support
        unsafe { std::env::set_var("DROID_LITE_UNSAVED_DIR", config.join("unsaved")) };
        // tests never start the kotlin-lsp installed on this Mac; the LSP test sets the fake one
        unsafe { std::env::set_var("DROID_LITE_LSP", "/nonexistent/droid-lite-no-lsp") };
        // nor any real phone: adb is missing unless a Logcat test sets the fake one
        unsafe { std::env::set_var("DROID_LITE_ADB", "/nonexistent/droid-lite-no-adb") };
        // nor GitHub: gh is missing unless a pull request test sets the fake one
        unsafe { std::env::set_var("DROID_LITE_GH", "/nonexistent/droid-lite-no-gh") };
        // previews draw by themselves: every test gets the stand-in worker and its own preview folder,
        // never the real JVM worker or ~/Library/Caches
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        unsafe {
            std::env::set_var(
                "DROID_LITE_PREVIEW_DIR",
                std::env::temp_dir().join(format!("dlpv-{name}-{}", std::process::id())),
            );
            std::env::set_var(
                "DROID_LITE_PREVIEW_WORKER",
                format!(
                    "python3 {}",
                    manifest
                        .join("tests/fixtures/fake_preview_worker.py")
                        .display()
                ),
            );
            std::env::set_var("FAKE_PREVIEW_PNG", manifest.join("assets/icon-256.png"));
            std::env::set_var("DROID_LITE_MAC_GUARD", "/nonexistent/mac-guard");
            std::env::remove_var("DROID_LITE_KTLINT");
        }
        // and never index the real Gradle cache of this Mac
        unsafe {
            std::env::set_var(
                "DROID_LITE_GRADLE_HOME",
                "/nonexistent/droid-lite-no-gradle",
            )
        };
        // nor read the real Android SDK, run sdkmanager or download library sources
        unsafe {
            std::env::set_var("DROID_LITE_ANDROID_SDK", "/nonexistent/droid-lite-no-sdk");
            std::env::set_var("DROID_LITE_SDKMANAGER", "/nonexistent/droid-lite-no-sdkmanager");
            std::env::set_var("DROID_LITE_MAVEN_REPOS", "file:///nonexistent/droid-lite-no-repo");
            std::env::set_var("DROID_LITE_SOURCES_DIR", config.join("sources"));
        }
        Fixture {
            root,
            config,
            _lock: lock,
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    fn harness(&self) -> Harness<'static, App> {
        let root = self.root.clone();
        let mut h = Harness::builder()
            .with_size([1440.0, 900.0])
            .build_eframe(move |cc| App::new(cc, Some(root)));
        wait(&mut h, "index", |a| {
            a.indexing.is_none() && a.index.read().symbol_count() > 0
        });
        // the setting is off by default; no server starts unless a test sets the fake one
        h.state_mut().settings.lsp = true;
        h
    }
}

fn wait(h: &mut Harness<'static, App>, what: &str, done: impl Fn(&App) -> bool) {
    for _ in 0..1500 {
        h.step();
        if done(h.state()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for: {what}");
}

/// Waits until the project's watcher is live (FSEvents starts a moment after the window opens)
/// and has delivered what happened before: rewrites `file` unchanged until the window applies an
/// event for it.
fn watcher_live(h: &mut Harness<'static, App>, file: &Path) {
    let text = std::fs::read(file).unwrap();
    super::disk::SEEN.take();
    for _ in 0..100 {
        std::fs::write(file, &text).unwrap();
        for _ in 0..10 {
            h.step();
            if super::disk::SEEN
                .with_borrow(|s| s.iter().any(|p| p.file_name() == file.file_name()))
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    panic!("the watcher never reported {}", file.display());
}

fn steps(h: &mut Harness<'static, App>, n: usize) {
    for _ in 0..n {
        h.step();
    }
}

fn key(h: &mut Harness<'static, App>, mods: Modifiers, k: Key) {
    h.key_press_modifiers(mods, k);
    steps(h, 3);
}

/// The start before the Code room (redesign PR 3a) had the tree, the right pane and the bottom
/// panel open. Tests written against that start open them here: only an open step.
fn open_panels(h: &mut Harness<'static, App>) {
    let a = h.state_mut();
    (a.show_project, a.show_right, a.show_bottom) = (true, true, true);
    steps(h, 2);
}

fn type_text(h: &mut Harness<'static, App>, s: &str) {
    h.event(Event::Text(s.into()));
    steps(h, 3);
}

fn tab<'a>(h: &'a Harness<'static, App>) -> &'a Tab {
    &h.state().tabs[h.state().active]
}

/// Moves the editor cursor to the first `needle` (+ `extra` bytes) the way a click would.
fn place_cursor(h: &mut Harness<'static, App>, needle: &str, extra: usize) {
    let app = h.state_mut();
    let t = &mut app.tabs[app.active];
    let at = t
        .text
        .find(needle)
        .unwrap_or_else(|| panic!("{needle} not in {}", t.path.display()))
        + extra;
    t.goto = Some(at);
    steps(h, 3);
    assert_eq!(tab(h).cursor, at);
}

fn open(h: &mut Harness<'static, App>, path: &Path) {
    h.state_mut().open_file(path, None);
    steps(h, 3);
}

#[test]
fn e2e_open_project_tree_and_index() {
    let f = Fixture::new("open");
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    let app = h.state();
    assert_eq!(app.project.as_ref().unwrap().name, "Demo");
    assert!(app.tree.iter().any(|n| n.label == "app"));
    assert!(app.index.read().find_type("UserRepository").is_some());
    h.get_by_label(&format!("{}  app", ic::PACKAGE)); // the module row is on screen
    assert_eq!(
        app.branch.as_deref().map(|b| b == "main" || b == "master"),
        Some(true)
    );
}

#[test]
fn e2e_navigation_search_goto_back() {
    let f = Fixture::new("nav");
    let mut h = f.harness();
    // ⌘O: go to class
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T); // Eclipse: Open Type
    assert!(
        h.state()
            .search
            .as_ref()
            .is_some_and(|s| s.kind == SearchKind::Class)
    );
    type_text(&mut h, "UsRe");
    assert_eq!(
        h.state().search.as_ref().unwrap().hits[0].name,
        "UserRepository"
    );
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert!(h.state().search.is_none());
    assert_eq!(
        tab(&h).path,
        f.path("app/src/main/java/com/demo/data/User.kt")
    );
    assert_eq!(
        &tab(&h).text[tab(&h).cursor..tab(&h).cursor + 14],
        "UserRepository"
    );
    // ⇧⌘O: go to file
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R); // Eclipse: Open Resource
    type_text(&mut h, "UserCard.kt");
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(
        tab(&h).path,
        f.path("app/src/main/java/com/demo/ui/UserCard.kt")
    );
    // ⌘B on a usage jumps to the declaration in another file
    place_cursor(&mut h, "user: User", 7);
    key(&mut h, Modifiers::NONE, Key::F3); // Eclipse: Open Declaration
    assert_eq!(
        tab(&h).path,
        f.path("app/src/main/java/com/demo/data/User.kt")
    );
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("User("));
    // ⌘[ goes back, ⌘] forward
    key(&mut h, Modifiers::COMMAND, Key::OpenBracket);
    assert_eq!(
        tab(&h).path,
        f.path("app/src/main/java/com/demo/ui/UserCard.kt")
    );
    key(&mut h, Modifiers::COMMAND, Key::CloseBracket);
    assert_eq!(
        tab(&h).path,
        f.path("app/src/main/java/com/demo/data/User.kt")
    );
    // ⌘E recent files lists both
    key(&mut h, Modifiers::COMMAND, Key::E);
    assert_eq!(h.state().search.as_ref().unwrap().hits.len(), 2);
    key(&mut h, Modifiers::NONE, Key::Escape);
    assert!(h.state().search.is_none());
    // ⌥F7 find usages of User
    place_cursor(&mut h, "class User(", 6);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::G); // Eclipse: References
    wait(&mut h, "usages", |a| {
        a.find_rx.is_none() && !a.found.is_empty()
    });
    assert!(
        h.state()
            .found
            .iter()
            .any(|f| f.path.ends_with("UserCard.kt"))
    );
}

#[test]
fn e2e_editing_completion_with_import_and_save() {
    let f = Fixture::new("complete");
    let mut h = f.harness();
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &card);
    let end = tab(&h).text.len();
    h.state_mut().tabs.last_mut().unwrap().goto = Some(end);
    steps(&mut h, 3);
    type_text(&mut h, "val repo = UserRe");
    let c = h.state().completion.as_ref().expect("completion popup");
    assert_eq!(c.items[0].label, "UserRepository");
    assert_eq!(
        c.items[0].import.as_deref(),
        Some("com.demo.data.UserRepository")
    );
    h.get_by_label("UserRepository"); // the popup row is visible
    key(&mut h, Modifiers::NONE, Key::Enter);
    let text = tab(&h).text.clone();
    assert!(text.ends_with("val repo = UserRepository"), "{text}");
    assert!(
        text.contains("import com.demo.data.User\nimport com.demo.data.UserRepository\n"),
        "{text}"
    );
    assert!(tab(&h).dirty());
    key(&mut h, Modifiers::COMMAND, Key::S);
    h.state_mut().wait_saves();
    assert!(!tab(&h).dirty());
    assert_eq!(std::fs::read_to_string(&card).unwrap(), text);
}

#[test]
fn e2e_a_click_on_a_completion_row_inserts_it() {
    let f = Fixture::new("complete-click");
    let mut h = f.harness();
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &card);
    let end = tab(&h).text.len();
    h.state_mut().tabs.last_mut().unwrap().goto = Some(end);
    steps(&mut h, 3);
    // the name
    type_text(&mut h, "val a = UserRe");
    let name = h.get_by_label("UserRepository").rect().center();
    click_at(&mut h, name, egui::PointerButton::Primary);
    let text = tab(&h).text.clone();
    assert!(text.ends_with("val a = UserRepository"), "{text}");
    assert!(text.contains("import com.demo.data.UserRepository\n"), "{text}");
    assert!(h.state().completion.is_none());
    // the detail text on the same row
    type_text(&mut h, "\nval b = UserRe");
    let c = h.state().completion.as_ref().expect("completion popup");
    assert_eq!(c.items[0].label, "UserRepository");
    assert!(c.items[0].import.is_none(), "imported by the first click");
    let detail = c.items[0].detail.clone();
    let detail = h.get_by_label(&detail).rect().center();
    click_at(&mut h, detail, egui::PointerButton::Primary);
    let text = tab(&h).text.clone();
    assert!(text.ends_with("val b = UserRepository"), "{text}");
}

#[test]
fn e2e_find_keeps_its_focus_with_the_pointer_resting_on_the_completion_popup() {
    let f = Fixture::new("complete-find");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    let end = tab(&h).text.len();
    h.state_mut().tabs.last_mut().unwrap().goto = Some(end);
    steps(&mut h, 3);
    type_text(&mut h, "val c = UserRe");
    let row = h.get_by_label("UserRepository").rect().center();
    h.event(Event::PointerMoved(row));
    steps(&mut h, 2);
    key(&mut h, Modifiers::COMMAND, Key::F);
    type_text(&mut h, "zz");
    let text = tab(&h).text.clone();
    assert!(text.ends_with("val c = UserRe"), "typing went to the editor: {text}");
    assert!(h.state().completion.is_none());
}

#[test]
fn e2e_typing_with_kotlin_lsp_sends_the_text_but_analyses_at_the_pause() {
    let f = Fixture::new("lsp-typing");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py");
    // SAFETY: tests run one at a time (SERIAL)
    unsafe { std::env::set_var("DROID_LITE_LSP", format!("python3 {}", script.display())) };
    let mut h = f.harness();
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &card);
    wait(&mut h, "lsp ready", |a| a.lsp.as_ref().is_some_and(|l| l.ready));
    // SAFETY: as above
    unsafe { std::env::remove_var("DROID_LITE_LSP") };
    let end = tab(&h).text.len();
    h.state_mut().tabs.last_mut().unwrap().goto = Some(end);
    steps(&mut h, 3);
    // one frame, well inside the typing pause (SETTLE): a slow machine cannot reach it first
    h.event(Event::Text("\nval x = UserRe".into()));
    h.step();
    assert!(h.state().completion.is_some());
    assert!(
        tab(&h).dirty_since.is_some(),
        "a completion keystroke must not run the whole-file analysis"
    );
    // the server got the typed text before the request: its item names the word at the cursor
    wait(&mut h, "lsp completion of the typed text", |a| {
        a.completion
            .as_ref()
            .is_some_and(|c| c.items.iter().any(|i| i.label == "typed:UserRe"))
    });
    wait(&mut h, "analysis at the pause", |a| a.tabs[a.active].dirty_since.is_none());
}

/// kotlin-lsp that ends as it starts (an expired build: exit 7) is named in one plain line with
/// its reason, kept until dismissed, and is not started again.
#[test]
fn e2e_a_kotlin_lsp_answer_keeps_our_own_entries_after_its_own() {
    // the server can miss a name the file already imports (or a library it did not load): our
    // entries stay after its own, each name once
    let f = Fixture::new("keep-own");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py");
    // SAFETY: tests run one at a time (SERIAL), so no other thread reads the environment now.
    unsafe {
        std::env::set_var("DROID_LITE_LSP", format!("python3 {}", script.display()));
        std::env::set_var("FAKE_LSP_COMPLETION_LABEL", "UserCard,UserRepository");
    }
    let mut h = f.harness();
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &card);
    wait(&mut h, "lsp ready", |a| a.lsp.as_ref().is_some_and(|l| l.ready));
    // SAFETY: as above; the server has started and read its environment
    unsafe {
        std::env::remove_var("DROID_LITE_LSP");
        std::env::remove_var("FAKE_LSP_COMPLETION_LABEL");
    }
    place_cursor(&mut h, "Column(modifier) {", "Column(modifier) {".len());
    key(&mut h, Modifiers::NONE, Key::Enter);
    type_text(&mut h, "Use");
    wait(&mut h, "lsp completion", |a| {
        a.completion
            .as_ref()
            .is_some_and(|c| c.items.iter().any(|i| i.label == "lspSuggestion"))
    });
    let labels: Vec<String> = h.state().completion.as_ref().unwrap().items.iter().map(|i| i.label.clone()).collect();
    assert_eq!(labels[0], "lspSuggestion", "{labels:?}");
    // `User` is imported already (no import to add): before, the answer dropped it
    assert!(labels.iter().any(|l| l == "User"), "{labels:?}");
    assert!(labels.iter().any(|l| l == "UserRepository"), "{labels:?}");
    assert_eq!(labels.iter().filter(|l| *l == "UserCard").count(), 1, "{labels:?}");
    let server = labels.iter().position(|l| l == "UserCard").unwrap();
    let ours = labels.iter().position(|l| l == "User").unwrap();
    assert!(server < ours, "the server's entries come first: {labels:?}");
    // our entry that adds the import stays next to the server's entry of that name, as before
    let items = &h.state().completion.as_ref().unwrap().items;
    assert!(
        items.iter().any(|i| i.label == "UserRepository"
            && i.import.as_deref() == Some("com.demo.data.UserRepository")),
        "{labels:?}"
    );
}

#[test]
fn e2e_a_full_kotlin_lsp_answer_still_leaves_room_for_our_import_entry() {
    // 79 server entries leave one place under the cap of 80: our entry that adds an import keeps
    // it, our plain ones come after it
    let f = Fixture::new("keep-own-full");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py");
    let labels: Vec<String> = (0..77).map(|i| format!("UseFiller{i}")).collect();
    // SAFETY: the Fixture holds the SERIAL lock, so no other test reads the environment now.
    unsafe {
        std::env::set_var("DROID_LITE_LSP", format!("python3 {}", script.display()));
        std::env::set_var("FAKE_LSP_COMPLETION_LABEL", labels.join(","));
    }
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    wait(&mut h, "lsp ready", |a| a.lsp.as_ref().is_some_and(|l| l.ready));
    // SAFETY: as above; the server has started and read its environment
    unsafe {
        std::env::remove_var("DROID_LITE_LSP");
        std::env::remove_var("FAKE_LSP_COMPLETION_LABEL");
    }
    place_cursor(&mut h, "Column(modifier) {", "Column(modifier) {".len());
    key(&mut h, Modifiers::NONE, Key::Enter);
    type_text(&mut h, "Use");
    wait(&mut h, "lsp completion", |a| {
        a.completion
            .as_ref()
            .is_some_and(|c| c.items.iter().any(|i| i.label == "lspSuggestion"))
    });
    let items = &h.state().completion.as_ref().unwrap().items;
    assert_eq!(items.len(), 80);
    let repo = items.iter().find(|i| i.label == "UserRepository").expect("our import entry under the cap");
    assert_eq!(repo.import.as_deref(), Some("com.demo.data.UserRepository"));
}

#[test]
fn e2e_an_outside_change_that_reloads_the_file_closes_its_completion() {
    let f = Fixture::new("keep-own-reload");
    let mut h = f.harness();
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &card);
    place_cursor(&mut h, "user: User", "user: Use".len());
    h.state_mut().update_completion(true);
    assert!(h.state().completion.is_some(), "a list for `Use`");
    // the word under the cursor is now another one, at the same offsets
    let text = CARD_KT.replace("user: User", "user: Long");
    let ctx = h.ctx.clone();
    h.state_mut()
        .apply_disk_changes(vec![super::disk::DiskChange::File(card.clone(), text, None)], &ctx);
    assert_eq!(tab(&h).text.matches("user: Long").count(), 1, "reloaded");
    assert!(h.state().completion.is_none(), "no entries for the text that is gone");
}

#[test]
fn e2e_a_completion_ends_when_an_edit_that_is_no_typing_puts_another_word_there() {
    // a line command (Delete Line, Move Line) changes the text without typing: same offsets,
    // another word, so Enter must not accept the old list
    let f = Fixture::new("keep-own-line-edit");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    place_cursor(&mut h, "user: User", "user: Use".len());
    h.state_mut().update_completion(true);
    assert!(h.state().completion.is_some(), "a list for `Use`");
    let app = h.state_mut();
    let t = &mut app.tabs[app.active];
    t.text = t.text.replace("user: User", "user: Long");
    steps(&mut h, 2);
    assert!(h.state().completion.is_none(), "no list for the word that is gone");
}

#[test]
fn e2e_a_template_and_a_name_of_one_label_both_stay_after_a_kotlin_lsp_answer() {
    // a top-level `row` in another package (it needs an import) and the `row` template: the answer,
    // with or without a `row` of its own, keeps both
    for extra in ["", "row"] {
        let f = Fixture::new(&format!("keep-own-row{}", extra.len()));
        std::fs::write(f.path("app/src/main/java/com/demo/data/Rows.kt"), "package com.demo.data\n\nfun row() = 1\n").unwrap();
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py");
        // SAFETY: the Fixture holds the SERIAL lock, so no other test reads the environment now.
        unsafe {
            std::env::set_var("DROID_LITE_LSP", format!("python3 {}", script.display()));
            std::env::set_var("FAKE_LSP_COMPLETION_LABEL", extra);
        }
        let mut h = f.harness();
        open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
        wait(&mut h, "lsp ready", |a| a.lsp.as_ref().is_some_and(|l| l.ready));
        // SAFETY: as above; the server has started and read its environment
        unsafe {
            std::env::remove_var("DROID_LITE_LSP");
            std::env::remove_var("FAKE_LSP_COMPLETION_LABEL");
        }
        place_cursor(&mut h, "Column(modifier) {", "Column(modifier) {".len());
        key(&mut h, Modifiers::NONE, Key::Enter);
        type_text(&mut h, "row");
        wait(&mut h, "lsp completion for row", |a| {
            a.completion
                .as_ref()
                .is_some_and(|c| c.items.iter().any(|i| i.label == "typed:row"))
        });
        let items = &h.state().completion.as_ref().unwrap().items;
        let rows = |f: fn(&Item) -> bool| items.iter().filter(|i| i.label == "row" && f(i)).count();
        assert_eq!(rows(|i| i.template.is_some()), 1, "server {extra:?}: the template");
        assert_eq!(rows(|i| i.import.as_deref() == Some("com.demo.data.row")), 1, "server {extra:?}: the name");
    }
}

#[test]
fn e2e_accepting_a_kotlin_lsp_entry_with_an_empty_edit_inserts_its_name() {
    // kotlin-lsp sends `newText: ""` and applies the entry with its own command: we insert the bare
    // name, never the parameters or the package of its label details, nor a label's parameters
    for (entry, name) in [("UseServerOnly|(seat: Int) (com.demo.data)", "UseServerOnly"), ("UseCall(x: Int)", "UseCall")] {
        let f = Fixture::new(&format!("lsp-empty-edit-{}", name.len()));
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py");
        // SAFETY: the Fixture holds the SERIAL lock, so no other test reads the environment now.
        unsafe {
            std::env::set_var("DROID_LITE_LSP", format!("python3 {}", script.display()));
            std::env::set_var("FAKE_LSP_EMPTY_EDIT", "1");
            std::env::set_var("FAKE_LSP_COMPLETION_LABEL", entry);
        }
        let mut h = f.harness();
        open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
        wait(&mut h, "lsp ready", |a| a.lsp.as_ref().is_some_and(|l| l.ready));
        // SAFETY: as above; the server has started and read its environment
        unsafe {
            for v in ["DROID_LITE_LSP", "FAKE_LSP_EMPTY_EDIT", "FAKE_LSP_COMPLETION_LABEL"] {
                std::env::remove_var(v);
            }
        }
        place_cursor(&mut h, "Column(modifier) {", "Column(modifier) {".len());
        key(&mut h, Modifiers::NONE, Key::Enter);
        type_text(&mut h, "Use");
        let label = entry.split('|').next().unwrap();
        wait(&mut h, "lsp completion", |a| {
            a.completion.as_ref().is_some_and(|c| c.items.iter().any(|i| i.label == label))
        });
        let c = h.state_mut().completion.as_mut().unwrap();
        c.selected = c.items.iter().position(|i| i.label == label).unwrap();
        h.state_mut().accept_completion();
        // the new line after `Column(modifier) {` holds exactly the name
        let text = tab(&h).text.clone();
        let line = text.lines().skip_while(|l| !l.ends_with("Column(modifier) {")).nth(1);
        assert_eq!(line.map(str::trim), Some(name), "{text}");
    }
}

#[test]
fn e2e_a_kotlin_lsp_that_exits_at_start_says_why_in_one_line() {
    // the reason on one stream, after a line on the other: a stream that is not read fails one turn
    for (name, first, last) in [("lsp-exit-out", " >&2", ""), ("lsp-exit-err", "", " >&2")] {
        let f = Fixture::new(name);
        let script = f.root.parent().unwrap().join("expired-lsp.sh");
        std::fs::write(
            &script,
            format!("echo 'starting kotlin-server'{first}\nsleep 1\necho 'This build of kotlin-server has expired'{last}\nexit 7\n"),
        )
        .unwrap();
        // SAFETY: tests run one at a time (SERIAL)
        unsafe { std::env::set_var("DROID_LITE_LSP", format!("sh {}", script.display())) };
        let mut h = f.harness();
        open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
        wait(&mut h, "the exit is reported", |a| !a.notices.is_empty());
        // SAFETY: as above
        unsafe { std::env::remove_var("DROID_LITE_LSP") };
        let lines: Vec<(&str, u32)> = h.state().notices.iter().map(|(l, n)| (l.as_str(), *n)).collect();
        assert_eq!(lines, [("sh stopped (exit 7): This build of kotlin-server has expired", 1)], "said once");
        assert!(h.state().lsp.is_none() && h.state().lsp_tried, "stopped, and not started again");
        steps(&mut h, 3);
        h.get_by_label("sh stopped (exit 7): This build of kotlin-server has expired");
    }
    assert_eq!(super::lsp_exit_line("kotlin-lsp", None, ""), "kotlin-lsp was stopped by a signal and gave no reason");
}

/// Starts the fake kotlin-lsp (reading each change `delay` seconds late), opens UserCard.kt and
/// puts the cursor at its end.
fn slow_lsp_at_end(name: &str, delay: &str) -> (Fixture, Harness<'static, App>, PathBuf) {
    let f = Fixture::new(name);
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py");
    // SAFETY: tests run one at a time (SERIAL)
    unsafe {
        std::env::set_var("DROID_LITE_LSP", format!("python3 {}", script.display()));
        std::env::set_var("FAKE_LSP_DELAY", delay);
    }
    let mut h = f.harness();
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &card);
    wait(&mut h, "lsp ready", |a| a.lsp.as_ref().is_some_and(|l| l.ready));
    // SAFETY: as above; the server has started
    unsafe {
        std::env::remove_var("DROID_LITE_LSP");
        std::env::remove_var("FAKE_LSP_DELAY");
    }
    let end = tab(&h).text.len();
    h.state_mut().tabs.last_mut().unwrap().goto = Some(end);
    steps(&mut h, 3);
    (f, h, card)
}

#[test]
fn e2e_an_empty_completion_list_keeps_enter_and_its_indent() {
    let (_f, mut h, _) = slow_lsp_at_end("lsp-empty", "8");
    // inside Column { … }: smart Enter indents the new line by 8
    place_cursor(&mut h, "Text(user.name)", "Text(user.name)".len());
    key(&mut h, Modifiers::NONE, Key::Enter);
    type_text(&mut h, "zzq");
    let c = h.state().completion.as_ref().expect("waiting for kotlin-lsp");
    assert!(c.items.is_empty(), "no local match for zzq");
    key(&mut h, Modifiers::NONE, Key::Enter);
    let text = tab(&h).text.clone();
    assert!(
        text.contains("\n        zzq\n        "),
        "Enter was eaten or lost its indent: {text}"
    );
}

#[test]
fn e2e_moving_the_cursor_out_of_the_word_closes_the_completion() {
    let f = Fixture::new("complete-move");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    let end = tab(&h).text.len();
    h.state_mut().tabs.last_mut().unwrap().goto = Some(end);
    steps(&mut h, 3);
    type_text(&mut h, "val a = UserRe");
    assert!(h.state().completion.is_some());
    // to just after "val a": out of "UserRe"
    for _ in 0.."= UserRe ".len() {
        key(&mut h, Modifiers::NONE, Key::ArrowLeft);
    }
    assert!(h.state().completion.is_none(), "the cursor left the word");
    // Enter is a plain newline there, not an accept over the wrong range (that panicked)
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert!(tab(&h).text.contains("val a\n"), "{}", tab(&h).text);
}

#[test]
fn e2e_a_completion_typed_while_kotlin_lsp_is_behind_asks_it_when_it_catches_up() {
    let (_f, mut h, card) = slow_lsp_at_end("lsp-behind", "3");
    // far more than a pipe holds: the server is behind for a few seconds
    let big = "x".repeat(2 << 20);
    let l = h.state_mut().lsp.as_mut().unwrap();
    l.did_change(&card, &big);
    l.did_change(&card, &big);
    assert!(l.busy());
    type_text(&mut h, "\nval x = UserRe");
    let c = h.state().completion.as_ref().expect("local items");
    assert!(!c.asked, "kotlin-lsp is not asked while it is behind");
    // once it caught up: the editor's text, then the request, so its item names the typed word
    wait(&mut h, "asked after it caught up", |a| {
        a.completion
            .as_ref()
            .is_some_and(|c| c.items.iter().any(|i| i.label == "typed:UserRe"))
    });
}

#[test]
fn e2e_lsp_writes_do_not_wait_for_a_slow_server_and_hold_one_copy_per_file() {
    let f = Fixture::new("lsp-slow");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py");
    // SAFETY: tests run one at a time (SERIAL); the fake reads each change 5 s late
    unsafe {
        std::env::set_var("DROID_LITE_LSP", format!("python3 {}", script.display()));
        std::env::set_var("FAKE_LSP_DELAY", "5");
    }
    let mut h = f.harness();
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &card);
    wait(&mut h, "lsp ready", |a| a.lsp.as_ref().is_some_and(|l| l.ready));
    // SAFETY: as above
    unsafe {
        std::env::remove_var("DROID_LITE_LSP");
        std::env::remove_var("FAKE_LSP_DELAY");
    }
    // far more than a pipe holds (64 KB on macOS): a direct write would wait for the server
    let big = "x".repeat(2 << 20);
    let t = std::time::Instant::now();
    let l = h.state_mut().lsp.as_mut().unwrap();
    l.did_change(&card, &big);
    l.did_change(&card, &big);
    assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
    assert!(l.busy(), "the queued text counts as backlog");
    // while it is behind, more changes keep only the newest text per file, not another copy each
    l.did_change(&card, "one");
    l.did_change(&card, "two");
    assert_eq!(l.held_files(), 1);
}

/// Run by hand: the frame time of each keystroke while typing names in a large file, with the
/// window's slowest parts. `DL_TYPING_LINES` sizes the file (default 4000), `DL_TYPING_LSP=1` adds
/// the fake kotlin-lsp, `FAKE_LSP_DELAY` (seconds) makes it slow to read each change.
#[test]
#[ignore]
fn measure_typing_keystroke_frames() {
    let f = Fixture::new("typing-measure");
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    let lines: usize = std::env::var("DL_TYPING_LINES").map_or(4000, |v| v.parse().unwrap());
    let mut text = std::fs::read_to_string(&card).unwrap();
    for i in 0..lines / 5 {
        text.push_str(&format!(
            "\nfun helper{i}(x: Int): Int {{\n    val y = x + {i}\n    return y\n}}\n"
        ));
    }
    std::fs::write(&card, &text).unwrap();
    let lsp = std::env::var("DL_TYPING_LSP").is_ok_and(|v| v == "1");
    if lsp {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py");
        // SAFETY: tests run one at a time (SERIAL)
        unsafe { std::env::set_var("DROID_LITE_LSP", format!("python3 {}", script.display())) };
    }
    let mut h = f.harness();
    open(&mut h, &card);
    if lsp {
        wait(&mut h, "lsp ready", |a| a.lsp.as_ref().is_some_and(|l| l.ready));
    }
    let end = tab(&h).text.len();
    h.state_mut().tabs.last_mut().unwrap().goto = Some(end);
    steps(&mut h, 5);
    let mut ms = Vec::new();
    let mut stages: std::collections::BTreeMap<&str, f32> = Default::default();
    for _ in 0..5 {
        type_text(&mut h, "\n    val v = ");
        for ch in "UserRepository.load".chars() {
            h.event(Event::Text(ch.to_string()));
            let t = std::time::Instant::now();
            h.step();
            ms.push(t.elapsed().as_secs_f64() * 1000.0);
            for (s, v) in &h.state().perf.last {
                *stages.entry(s).or_default() += v;
            }
            steps(&mut h, 2);
        }
    }
    let mut sorted = ms.clone();
    sorted.sort_by(f64::total_cmp);
    let pick = |q: f64| sorted[((sorted.len() - 1) as f64 * q) as usize];
    println!(
        "TYPING lines={lines} lsp={lsp} delay={} keys={} median={:.2}ms p90={:.2}ms max={:.2}ms",
        std::env::var("FAKE_LSP_DELAY").unwrap_or_default(),
        ms.len(),
        pick(0.5),
        pick(0.9),
        pick(1.0)
    );
    let mut st: Vec<_> = stages.into_iter().collect();
    st.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (s, v) in st.iter().take(6) {
        println!("  stage {s}: {:.2} ms per key", v / ms.len() as f32);
    }
}

#[test]
fn e2e_compose_panel_tree_stability_lints_preview_render() {
    let f = Fixture::new("compose");
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    place_cursor(&mut h, "Column(", 0);
    steps(&mut h, 3);
    // only the previews by default: the UI tree is behind "Structure", which is remembered
    assert!(
        h.query_by_label("Column").is_none(),
        "the UI tree is hidden by default"
    );
    h.get_by_label(&format!("{}  Structure", ic::TREE_STRUCTURE))
        .click();
    steps(&mut h, 3);
    assert!(
        h.state().show_structure,
        "the toggle turns the structure on"
    );
    for label in ["Column", "Text"] {
        h.get_by_label(label);
    }
    let view = h.state().compose_view.as_ref().unwrap();
    assert_eq!(view.tree[0].name, "Column");
    // stability is inline now: a badge after `fun UserCard(` says one parameter is unstable
    let a = tab(&h).annotations.as_ref().expect("annotations");
    let badge = a
        .badges
        .iter()
        .find(|b| b.line == 5)
        .expect("badge on the UserCard line");
    assert!(badge.text.ends_with("1 unstable"), "{}", badge.text);
    assert_eq!(
        badge.stability.params[0].verdict,
        crate::compose::Verdict::Unstable,
        "User has a var"
    );
    assert!(
        h.query_by_label("UNSTABLE").is_none(),
        "no separate stability section any more"
    );
    // a hint per parameter: on a one-line signature an underline under each name
    fn name_at(text: &str, b: &super::gutter::Badge, i: usize) -> String {
        let r = &b.params[i].chars;
        text.chars().skip(r.start).take(r.len()).collect()
    }
    assert_eq!(badge.params.len(), 2);
    assert!(badge.params.iter().all(|p| !p.own_line && p.line == 5));
    assert_eq!(name_at(&tab(&h).text, badge, 0), "user");
    assert_eq!(name_at(&tab(&h).text, badge, 1), "modifier");
    // one parameter per line: a chip at the end of each line
    let multi = f.path("app/src/main/java/com/demo/ui/Multi.kt");
    std::fs::write(
        &multi,
        "package com.demo.ui\n\nimport com.demo.data.User\n\n@Composable\nfun Multi(\n    user: User,\n    tags: List<String>,\n    modifier: Modifier = Modifier,\n) {}\n",
    )
    .unwrap();
    open(&mut h, &multi);
    steps(&mut h, 3);
    let a = tab(&h).annotations.as_ref().expect("annotations");
    let badge = a
        .badges
        .iter()
        .find(|b| b.line == 5)
        .expect("badge on fun Multi(");
    let hints: Vec<(usize, bool, String, crate::compose::Verdict)> = badge
        .params
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let st = &badge.stability.params[p.param];
            (
                p.line,
                p.own_line,
                name_at(&tab(&h).text, badge, i),
                st.verdict,
            )
        })
        .collect();
    use crate::compose::Verdict::{Stable, Unstable};
    assert_eq!(
        hints,
        vec![
            (6, true, "user".into(), Unstable),
            (7, true, "tags".into(), Unstable),
            (8, true, "modifier".into(), Stable),
        ]
    );
    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        h.render()
            .unwrap()
            .save(Path::new(&dir).join("e2e-param-stability.png"))
            .unwrap();
    }
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    steps(&mut h, 3);
    let rules: Vec<&str> = tab(&h).lints.iter().map(|l| l.rule).collect();
    assert!(
        rules.contains(&"remember-state") && rules.contains(&"modifier-default"),
        "{rules:?}"
    );
    // previews draw by themselves (no click) through the preview worker (the fixture's stand-in), no Gradle
    wait(
        &mut h,
        "preview picture",
        |a| matches!(a.previews.cards.as_slice(), [(name, Ok(_))] if name == "UserCardPreview"),
    );
    assert!(h.state().gradle.is_none(), "no Gradle run for a preview");
    assert!(
        h.query_all_by_label("UserCardPreview").count() >= 2,
        "the card title beside the list link"
    );
    // a file that does not compile shows the compiler's text on the card
    let broken = f.path("app/src/main/java/com/demo/ui/BrokenPreview.kt");
    std::fs::write(
        &broken,
        "package com.demo.ui\n\nimport androidx.compose.ui.tooling.preview.Preview\n\n@Preview\n@Composable\nfun BrokenCardPreview() { Oops() }\n",
    )
    .unwrap();
    open(&mut h, &broken);
    wait(&mut h, "error card", |a| {
        a.previews.file.as_deref() == Some(broken.as_path())
            && matches!(a.previews.cards.as_slice(), [(_, Err(e))] if e.contains("unresolved reference 'Oops'"))
    });
}

#[test]
fn e2e_gradle_run_and_click_error() {
    let f = Fixture::new("gradle");
    let mut h = f.harness();
    h.get_by_label("Build").click(); // the Build room's tab holds Run task
    steps(&mut h, 2);
    h.get_by_label(&format!("{}  Run task", ic::PLAY)).click();
    steps(&mut h, 2);
    wait(&mut h, "build", |a| {
        a.gradle.is_none() && a.console.iter().any(|l| l.contains("Gradle finished: OK"))
    });
    h.state_mut().gradle_task = "failingTask".into();
    steps(&mut h, 2);
    h.get_by_label(&format!("{}  Run task", ic::PLAY)).click();
    steps(&mut h, 2);
    wait(&mut h, "failing build", |a| {
        a.gradle.is_none() && a.console.iter().any(|l| l.contains("exit 1"))
    });
    h.get_by_label_contains("Unresolved reference 'oops'")
        .click();
    steps(&mut h, 3);
    assert!(tab(&h).path.ends_with("UserCard.kt"));
    assert!(
        tab(&h).text[tab(&h).cursor..].starts_with("count ="),
        "line 7, column 9"
    );
}

#[test]
fn e2e_refactor_rename_preview_apply_file_rename_and_undo() {
    let f = Fixture::new("rename");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    let card_kt = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &card_kt);
    open(&mut h, &user);
    place_cursor(&mut h, "class User(", 6);
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::R); // Eclipse: Rename
    assert!(matches!(
        h.state().refactor,
        Some(refactor_ui::Refactor::RenameInput { .. })
    ));
    for _ in 0.."User".len() {
        key(&mut h, Modifiers::NONE, Key::Backspace);
    }
    type_text(&mut h, "Person");
    key(&mut h, Modifiers::NONE, Key::Enter);
    wait(&mut h, "rename preview", |a| {
        matches!(a.refactor, Some(refactor_ui::Refactor::Preview(_)))
    });
    h.get_by_label_contains("Also rename file User.kt → Person.kt");
    h.get_by_label("Apply").click();
    steps(&mut h, 3);
    let person = f.path("app/src/main/java/com/demo/data/Person.kt");
    assert!(!user.exists() && person.exists(), "file renamed");
    assert!(
        std::fs::read_to_string(&person)
            .unwrap()
            .contains("data class Person(")
            && std::fs::read_to_string(&person)
                .unwrap()
                .contains("List<Person>")
    );
    let card =
        std::fs::read_to_string(f.path("app/src/main/java/com/demo/ui/UserCard.kt")).unwrap();
    assert!(
        card.contains("import com.demo.data.Person")
            && card.contains("user: Person")
            && card.contains("Person(\"a\", 1)"),
        "{card}"
    );
    assert!(
        card.contains("fun UserCard("),
        "a longer name that starts the same is not touched"
    );
    assert_eq!(tab(&h).path, person, "the open tab follows the file");
    // the open files' symbols are read once, for their tabs and the index
    h.state().index.settle();
    assert!(
        index_shares_tab_symbols(h.state(), &card_kt),
        "a rewritten file"
    );
    assert!(index_shares_tab_symbols(h.state(), &person), "a moved file");
    // typing since then, which the undo replaces, stays in local history
    let a = h.state().active;
    h.state_mut().tabs[a].text.push_str("// later\n");
    let typed = tab(&h).text.clone();
    // Refactor menu → Undo
    h.get_by_label("Refactor").click();
    steps(&mut h, 2);
    h.get_by_label_contains("Undo rename User → Person").click();
    steps(&mut h, 3);
    assert!(user.exists() && !person.exists());
    assert_eq!(std::fs::read_to_string(&user).unwrap(), USER_KT);
    assert_eq!(newest_version(&user), Some(typed));
}

#[test]
fn e2e_refactor_extract_variable_and_optimize_imports() {
    let f = Fixture::new("extract");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    place_cursor(&mut h, "user.name", 0);
    for _ in 0.."user.name".len() {
        key(&mut h, Modifiers::SHIFT, Key::ArrowRight);
    }
    assert_eq!(&tab(&h).text[tab(&h).selection.clone()], "user.name");
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::L); // Eclipse: Extract Local Variable
    assert!(matches!(
        h.state().refactor,
        Some(refactor_ui::Refactor::Extract { .. })
    ));
    key(&mut h, Modifiers::NONE, Key::Enter);
    let text = tab(&h).text.clone();
    assert!(
        text.contains("        val name = user.name\n        Text(name)"),
        "{text}"
    );
    // optimize imports drops an unused one
    let at = text.find("import com.demo.data.User\n").unwrap();
    h.state_mut()
        .tabs
        .last_mut()
        .unwrap()
        .text
        .insert_str(at, "import java.util.UUID\n");
    h.state_mut().tabs.last_mut().unwrap().reanalyse();
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::O); // Eclipse: Organize Imports
    assert!(
        !tab(&h).text.contains("java.util.UUID")
            && tab(&h).text.contains("import com.demo.data.User\n")
    );
}

#[test]
fn e2e_reload_when_file_changes_on_disk() {
    let f = Fixture::new("reload");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    watcher_live(&mut h, &user);
    std::fs::write(&user, "package com.demo.data\n\nclass Changed\n").unwrap();
    wait(&mut h, "reload", |a| {
        a.tabs[a.active].text.contains("class Changed")
    });
    assert!(h.state().index.read().find_type("Changed").is_some());
    // with unsaved edits the user is asked instead
    type_text(&mut h, "x");
    std::fs::write(&user, "package com.demo.data\n\nclass Again\n").unwrap();
    wait(&mut h, "conflict bar", |a| a.tabs[a.active].disk_changed);
    let typed = tab(&h).text.clone();
    h.get_by_label("Reload from disk").click();
    steps(&mut h, 3);
    assert!(tab(&h).text.contains("class Again") && !tab(&h).dirty());
    assert_eq!(
        newest_version(&user),
        Some(typed),
        "the dropped edits are in local history"
    );
    // a new file shows up in the tree and the index
    std::fs::write(
        f.path("app/src/main/java/com/demo/data/Extra.kt"),
        "package com.demo.data\nclass Extra\n",
    )
    .unwrap();
    wait(&mut h, "new file", |a| {
        a.index.read().find_type("Extra").is_some()
    });
}

#[test]
fn e2e_git_blame_history_and_commit_diff() {
    let f = Fixture::new("git");
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    open(&mut h, &f.path("app/src/main/java/com/demo/data/User.kt"));
    wait(&mut h, "blame", |a| a.tabs[a.active].git.blame.is_some());
    let b = tab(&h).git.blame.clone().unwrap();
    assert_eq!(b.line(0).unwrap().author, "Test Author");
    assert_eq!(b.line(0).unwrap().summary, "Initial commit");
    // a new unsaved line is "not committed"
    place_cursor(&mut h, "data class", 0);
    type_text(&mut h, "// new\n");
    wait(&mut h, "re-blame", |a| {
        a.tabs[a.active]
            .git
            .blame
            .as_ref()
            .is_some_and(|b| b.line(2).is_some_and(|c| c.is_uncommitted()))
    });
    // Current changes tab: history and the commit's diff
    h.get_by_label(&format!("{}  Current changes", ic::GIT_PULL_REQUEST))
        .click();
    wait(&mut h, "history", |a| a.git_history_len() == 1);
    h.get_by_label("Initial commit");
    h.get_by_label("Blame column").click();
    steps(&mut h, 2);
    assert!(h.state().git.show_column);
    let sha = crate::git::history(&f.path("app/src/main/java/com/demo/data/User.kt"), 1)[0]
        .short()
        .to_string();
    h.get_by_label(&sha).scroll_to_me();
    steps(&mut h, 3);
    h.get_by_label(&sha).click();
    wait(&mut h, "commit window", |a| {
        a.commit_lines()
            .is_some_and(|l| l.iter().any(|l| l == "+class UserRepository {"))
    });
}

#[test]
fn e2e_kotlin_lsp_starts_only_when_settings_turn_it_on() {
    let f = Fixture::new("lsp-off");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py");
    // SAFETY: tests run one at a time (SERIAL)
    unsafe { std::env::set_var("DROID_LITE_LSP", format!("python3 {}", script.display())) };
    let mut h = f.harness();
    // settings saved by a version without this setting
    std::fs::create_dir_all(&f.config).unwrap();
    std::fs::write(f.config.join("settings.json"), r#"{ "font_size": 15.0 }"#).unwrap();
    h.state_mut().settings = comfort::Settings::load();
    assert_eq!(h.state().settings.font_size, 15.0, "read from the file");
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    steps(&mut h, 5);
    assert!(h.state().lsp.is_none(), "off by default: opening a code file starts no server");
    let toggle = |h: &mut Harness<'static, App>| {
        h.get_by_label_contains("runs a Gradle sync").click();
        steps(h, 3);
    };
    key(&mut h, Modifiers::COMMAND, Key::Comma);
    toggle(&mut h);
    wait(&mut h, "fake error", |a| !a.tabs[a.active].diagnostics.is_empty());
    assert!(comfort::Settings::load().lsp, "saved");
    // off in the middle of a rename and a Find references
    h.state_mut().refactor = Some(refactor_ui::Refactor::Searching {
        old: "count".into(),
        new: "clicks".into(),
        since: std::time::Instant::now(),
        rx: None,
    });
    h.state_mut().lsp_found = Some(Vec::new());
    toggle(&mut h);
    assert!(h.state().lsp.is_none(), "off stops the server");
    assert!(tab(&h).diagnostics.is_empty(), "and its errors go");
    assert!(h.state().lsp_found.is_none(), "and its references");
    assert!(
        !matches!(h.state().refactor, Some(refactor_ui::Refactor::Searching { rx: None, .. })),
        "the rename does not wait for the stopped server"
    );
    wait(&mut h, "text search rename", |a| matches!(&a.refactor, Some(refactor_ui::Refactor::Preview(_))));
    h.state_mut().refactor = None;
    toggle(&mut h);
    assert!(h.state().lsp.is_some(), "on again starts it again");
    // SAFETY: as above
    unsafe { std::env::remove_var("DROID_LITE_LSP") };
}

#[test]
fn e2e_kotlin_lsp_syncs_one_variant_and_falls_back_to_all() {
    let f = Fixture::new("lsp-one-variant");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py");
    let (log, cache) = (f.config.join("syncs.txt"), f.config.join("my cache"));
    std::fs::create_dir_all(&f.config).unwrap();
    // SAFETY: tests run one at a time (SERIAL)
    unsafe {
        std::env::set_var("DROID_LITE_LSP", format!("python3 {}", script.display()));
        std::env::set_var("FAKE_LSP_LOG", &log);
        std::env::set_var("DROID_LITE_CACHE_DIR", &cache);
    }
    let syncs = || -> Vec<String> {
        let t = std::fs::read_to_string(&log).unwrap_or_default();
        t.lines().map(String::from).collect()
    };
    let scripts = || std::fs::read_dir(cache.join("kotlin-lsp")).map_or(0, |d| {
        d.filter(|e| e.as_ref().unwrap().path().extension().unwrap() == "gradle").count()
    });
    let mut h = f.harness();
    assert!(comfort::Settings::default().lsp_one_variant, "on when the server is on");
    h.state_mut().variant = "freeDebug".into();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    wait(&mut h, "first start", |a| !a.tabs[a.active].diagnostics.is_empty());
    assert_eq!(syncs().len(), 1);
    assert!(syncs()[0].starts_with("freeDebug True"), "the picked variant and the script: {:?}", syncs());
    assert_eq!(scripts(), 1, "the next one is there, the server deleted the first");

    // a changed build file syncs again: limited too, and a half-typed one is no reason to lift the limit
    let build = f.path("app/build.gradle.kts");
    let good = std::fs::read_to_string(&build).unwrap();
    let (twice, cancel) = (format!("{good}\n// sync twice\n"), format!("{good}\n// cancel\n"));
    for (text, status, n) in [(format!("{good}\nbroken("), "could not sync the project", 1), (twice, "", 2), (cancel, "", 2), (good, "", 1)] {
        h.state_mut().status.clear();
        std::fs::write(&build, text).unwrap();
        let before = syncs().len();
        // told here at once; the file watcher may tell it again
        h.state_mut().lsp.as_mut().unwrap().files_changed(&[(build.clone(), 2)]);
        wait(&mut h, "sync again", |a| syncs().len() >= before + n && a.status.contains(status));
        assert!(syncs().iter().all(|s| s.starts_with("freeDebug True")), "{:?}", syncs());
    }
    assert!(!h.state().lsp_every_variant);
    let restart = |h: &mut Harness<'static, App>| {
        for on in [false, true] {
            h.state_mut().settings.lsp = on;
            h.state_mut().lsp_switched();
        }
    };
    h.state_mut().settings.lsp = false;
    h.state_mut().lsp_switched();
    assert_eq!(scripts(), 0, "the script goes with its server");

    // the option off: every variant, as kotlin-lsp does it alone
    h.state_mut().settings.lsp_one_variant = false;
    restart(&mut h);
    wait(&mut h, "start without the limit", |a| !a.tabs[a.active].diagnostics.is_empty());
    assert_eq!(syncs().last().unwrap(), "None False");
    assert_eq!(scripts(), 0);

    // the limited sync fails: one restart that syncs every variant
    h.state_mut().settings.lsp_one_variant = true;
    unsafe { std::env::set_var("FAKE_LSP_SYNC_FAILS", "one") };
    let before = syncs().len();
    restart(&mut h);
    wait(&mut h, "fallback", |a| a.lsp_every_variant && !a.tabs[a.active].diagnostics.is_empty());
    steps(&mut h, 10);
    assert_eq!(syncs().len(), before + 2, "{:?}", syncs());
    assert!(syncs()[before].starts_with("freeDebug True"));
    assert_eq!(syncs()[before + 1], "None False");
    assert!(h.state().status.contains("trying all of them"), "{}", h.state().status);
    assert!(h.state().lsp.is_some());

    // both fail: said, and not started again
    unsafe { std::env::set_var("FAKE_LSP_SYNC_FAILS", "all") };
    restart(&mut h);
    wait(&mut h, "failure in the status", |a| a.status.contains("could not sync the project"));
    steps(&mut h, 10);
    assert_eq!(syncs().len(), before + 4, "off and on tries the limit again, once: {:?}", syncs());
    assert!(syncs()[before + 2].starts_with("freeDebug True"));
    unsafe {
        for v in ["DROID_LITE_LSP", "FAKE_LSP_LOG", "FAKE_LSP_SYNC_FAILS", "DROID_LITE_CACHE_DIR"] {
            std::env::remove_var(v);
        }
    }
}

#[test]
fn e2e_kotlin_lsp_completion_diagnostics_definition_rename() {
    let f = Fixture::new("lsp");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py");
    // SAFETY: tests run one at a time (SERIAL), so no other thread reads the environment now.
    unsafe { std::env::set_var("DROID_LITE_LSP", format!("python3 {}", script.display())) };
    let mut h = f.harness();

    assert!(
        h.state().lsp.is_none(),
        "kotlin-lsp waits until a code file opens"
    );
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &card);
    wait(&mut h, "lsp ready", |a| {
        a.lsp.as_ref().is_some_and(|l| l.ready)
    });
    // SAFETY: as above; the server has started, so the variable is no longer needed
    unsafe { std::env::remove_var("DROID_LITE_LSP") };
    wait(&mut h, "diagnostics", |a| {
        a.tabs[a.active]
            .diagnostics
            .iter()
            .any(|d| d.2 == "fake error from lsp")
    });
    // ⌃Space asks the server; its item replaces the local list
    place_cursor(&mut h, "Column", 3);
    key(&mut h, Modifiers::CTRL, Key::Space);
    wait(&mut h, "lsp completion", |a| {
        a.completion
            .as_ref()
            .is_some_and(|c| c.items.iter().any(|i| i.label == "lspSuggestion"))
    });
    key(&mut h, Modifiers::NONE, Key::Escape);
    // rename goes through the server
    place_cursor(&mut h, "val count", 4);
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::R);
    for _ in 0.."count".len() {
        key(&mut h, Modifiers::NONE, Key::Backspace);
    }
    type_text(&mut h, "clicks");
    key(&mut h, Modifiers::NONE, Key::Enter);
    wait(
        &mut h,
        "lsp rename preview",
        |a| matches!(&a.refactor, Some(refactor_ui::Refactor::Preview(p)) if p.source_name() == "kotlin-lsp"),
    );
    h.get_by_label("Apply").click();
    steps(&mut h, 3);
    assert!(
        std::fs::read_to_string(&card)
            .unwrap()
            .contains("val clicks = mutableStateOf(0)")
    );
    // ⇧⌘G goes through the server too
    place_cursor(&mut h, "user.name", 1);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::G);
    wait(&mut h, "lsp references", |a| {
        a.found.len() == 2 && a.status.contains("kotlin-lsp")
    });
    steps(&mut h, 5);
    assert!(
        h.state().found.iter().all(|l| !l.path.ends_with("Gone.kt")),
        "a place the server knows in a deleted file is dropped"
    );
    // a file deleted on disk is reported to the server
    std::fs::remove_file(&card).unwrap();
    wait(&mut h, "server told of the delete", |a| {
        a.tabs
            .iter()
            .any(|t| t.path == card && t.diagnostics.iter().any(|d| d.2 == "watched 3"))
    });
    // its tab stays open, but its places no longer count as references
    wait(&mut h, "tab marked deleted", |a| {
        a.tabs.iter().any(|t| t.path == card && t.deleted)
    });
    h.state_mut().found.clear();
    place_cursor(&mut h, "user.name", 1);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::G);
    wait(&mut h, "search done", |a| a.find_rx.is_none());
    steps(&mut h, 20);
    assert!(
        h.state().found.iter().all(|l| l.path != card),
        "{:?}",
        h.state().found.iter().map(|l| &l.path).collect::<Vec<_>>()
    );
}

#[test]
fn e2e_memory_stays_flat_over_repeated_work() {
    let f = Fixture::new("memory");
    let mut h = f.harness();
    let files = [
        f.path("app/src/main/java/com/demo/data/User.kt"),
        f.path("app/src/main/java/com/demo/ui/UserCard.kt"),
    ];
    let cycle = |h: &mut Harness<'static, App>| {
        let root = f.root.clone();
        let ctx = h.ctx.clone();
        h.state_mut().open_project(&root, &ctx);
        wait(h, "index", |a| {
            a.indexing.is_none() && a.index.read().symbol_count() > 0
        });
        for p in &files {
            open(h, p);
            type_text(h, "abc");
            wait(h, "blame", |a| a.tabs[a.active].git.blame.is_some());
            key(h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
            type_text(h, "User");
            key(h, Modifiers::NONE, Key::Escape);
            h.state_mut().revert();
            key(h, Modifiers::COMMAND, Key::W);
        }
        steps(h, 5);
    };
    for _ in 0..3 {
        cycle(&mut h); // warm-up: caches, thread pools, egui memory reach their size
    }
    let before = crate::alloc_count::live_bytes();
    for _ in 0..15 {
        cycle(&mut h);
    }
    let grown = crate::alloc_count::live_bytes() - before;
    assert!(
        grown < 1_000_000,
        "live heap grew by {grown} bytes over 15 cycles"
    );
}

#[test]
fn e2e_snapshot_for_review() {
    let f = Fixture::new("snapshot");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    place_cursor(&mut h, "Column(", 0);
    wait(&mut h, "blame", |a| a.tabs[a.active].git.blame.is_some());
    steps(&mut h, 5);
    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        let img = h.render().expect("render needs the wgpu feature");
        img.save(Path::new(&dir).join("e2e-snapshot.png")).unwrap();
    }
    // a second snapshot with gutter icons and an inline stability badge on one screen
    std::fs::write(f.path("app/src/main/java/com/demo/data/Repo.kt"), REPO_KT).unwrap();
    let both = format!(
        "{CARD_KT}\n{}",
        REPO_KT.replace("package com.demo.data\n", "")
    );
    std::fs::write(f.path("app/src/main/java/com/demo/ui/Both.kt"), both).unwrap();
    wait(&mut h, "index Both", |a| {
        a.index.read().find_type("FakeRepo").is_some()
    });
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/Both.kt"));
    place_cursor(&mut h, "fun UserCard", 4);
    wait(&mut h, "blame", |a| a.tabs[a.active].git.blame.is_some());
    steps(&mut h, 5);
    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        h.render()
            .unwrap()
            .save(Path::new(&dir).join("e2e-gutter.png"))
            .unwrap();
    }
    // the same screen in the light theme
    let ctx = h.ctx.clone();
    comfort::Settings {
        light: true,
        ..Default::default()
    }
    .apply(&ctx);
    h.state_mut().tabs.iter_mut().for_each(|t| t.recolor = true);
    steps(&mut h, 5);
    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        h.render()
            .unwrap()
            .save(Path::new(&dir).join("e2e-light.png"))
            .unwrap();
    }
}

#[test]
fn e2e_eclipse_line_commands_and_go_to_line() {
    let f = Fixture::new("lines");
    let mut h = f.harness();
    assert_eq!(
        h.state().keymap,
        Keymap::Eclipse,
        "Eclipse is the default keymap"
    );
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    // ⌘L go to line 9, column 9
    key(&mut h, Modifiers::COMMAND, Key::L);
    assert!(
        h.state()
            .search
            .as_ref()
            .is_some_and(|s| s.kind == SearchKind::GotoLine)
    );
    type_text(&mut h, "9:9");
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("Text(user.name)"));
    // ⌘/ comments the line, again uncomments
    key(&mut h, Modifiers::COMMAND, Key::Slash);
    assert!(tab(&h).text.contains("        // Text(user.name)"));
    key(&mut h, Modifiers::COMMAND, Key::Slash);
    assert_eq!(tab(&h).text, CARD_KT);
    // ⌥↑ moves it above `Column(`; ⌥↓ moves it back
    key(&mut h, Modifiers::ALT, Key::ArrowUp);
    assert!(
        tab(&h)
            .text
            .contains("        Text(user.name)\n    Column(modifier) {"),
        "{}",
        tab(&h).text
    );
    key(&mut h, Modifiers::ALT, Key::ArrowDown);
    assert_eq!(tab(&h).text, CARD_KT);
    // ⌥⌘↓ duplicates, ⌘D deletes
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::ArrowDown);
    assert_eq!(tab(&h).text.matches("Text(user.name)").count(), 2);
    key(&mut h, Modifiers::COMMAND, Key::D);
    assert_eq!(tab(&h).text, CARD_KT);
    // ⌘O quick outline lists this file's declarations
    key(&mut h, Modifiers::COMMAND, Key::O);
    let hits: Vec<String> = h
        .state()
        .search
        .as_ref()
        .unwrap()
        .hits
        .iter()
        .map(|h| h.name.clone())
        .collect();
    assert!(
        hits.contains(&"UserCard".to_string()) && hits.contains(&"UserCardPreview".to_string()),
        "{hits:?}"
    );
    key(&mut h, Modifiers::NONE, Key::Escape);
    // ⌘3 search everywhere, ⇧⌘L shortcut cheat sheet
    key(&mut h, Modifiers::COMMAND, Key::Num3);
    assert!(
        h.state()
            .search
            .as_ref()
            .is_some_and(|s| s.kind == SearchKind::Everywhere)
    );
    key(&mut h, Modifiers::NONE, Key::Escape);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::L);
    h.get_by_label("Open type / class");
    h.get_by_label("⇧⌘T");
}

#[test]
fn e2e_find_references_lists_code_and_xml_not_strings() {
    let f = Fixture::new("refs");
    std::fs::write(f.path("app/src/main/res/layout_user.xml"), "").ok();
    std::fs::create_dir_all(f.path("app/src/main/res/layout")).unwrap();
    std::fs::write(
        f.path("app/src/main/res/layout/user_card.xml"),
        "<com.demo.ui.UserCardView tools:context=\"User\" />\n",
    )
    .unwrap();
    std::fs::write(f.path("README.md"), "The User of the app\n").unwrap();
    std::fs::write(
        f.path("app/src/main/java/com/demo/ui/Strings.kt"),
        "package com.demo.ui\nimport com.demo.data.User\nval s = \"User\" // User\nval u: User? = null\n",
    )
    .unwrap();
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/data/User.kt"));
    place_cursor(&mut h, "class User(", 6);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::G);
    wait(&mut h, "references", |a| {
        a.find_rx.is_none() && !a.found.is_empty()
    });
    let found = &h.state().found;
    let in_file = |name: &str| found.iter().filter(|f| f.path.ends_with(name)).count();
    assert_eq!(in_file("User.kt"), 2, "declaration and List<User>");
    assert_eq!(
        in_file("UserCard.kt"),
        3,
        "import, parameter, constructor call: {:?}",
        found.iter().map(|f| &f.text).collect::<Vec<_>>()
    );
    assert_eq!(
        in_file("Strings.kt"),
        2,
        "the import and the type, not the string or the comment"
    );
    assert_eq!(in_file("user_card.xml"), 1, "XML is searched as text");
    assert_eq!(in_file("README.md"), 0, "a word in prose is not a use");
    h.get_by_label_contains("References to `User`");
    // every row sits exactly one list step below the last, so scrolling never jumps
    {
        let font = egui::FontId::monospace(crate::theme::font_size());
        let step =
            h.ctx.fonts_mut(|f| f.row_height(&font)) + h.ctx.global_style().spacing.item_spacing.y;
        // the result rows, not the links above the code
        let editor = h
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .rect();
        let rows: Vec<f32> = h
            .get_all_by_role(egui::accesskit::Role::Link)
            .map(|n| n.rect().center().y)
            .filter(|&y| y > editor.bottom())
            .collect();
        assert!(rows.len() >= 3, "{rows:?}");
        for w in rows.windows(2) {
            assert!((w[1] - w[0] - step).abs() < 0.5, "step {step}: {rows:?}");
        }
    }
    // clicking a result opens it
    h.get_by_label_contains("val u: User? = null").click();
    steps(&mut h, 3);
    assert!(tab(&h).path.ends_with("Strings.kt"));
}

#[test]
fn e2e_find_references_on_a_local_name_stays_in_its_function() {
    let f = Fixture::new("localrefs");
    let file = f.path("app/src/main/java/com/demo/data/Steps.kt");
    std::fs::write(
        &file,
        "package com.demo.data\n\nfun first(limit: Int): Int {\n    val total = limit + 1\n    println(total)\n    return listOf(1).sumOf { total + it }\n}\n\nfun second(): Int {\n    val total = 2\n    return total\n}\n",
    )
    .unwrap();
    std::fs::write(
        f.path("app/src/main/java/com/demo/data/Other.kt"),
        "package com.demo.data\n\nfun other(limit: Int, total: Int) = total + limit\n\nval three = first(limit = 3)\n",
    )
    .unwrap();
    let mut h = f.harness();
    open(&mut h, &file);
    let mut lines = |needle: &str, extra: usize| {
        place_cursor(&mut h, needle, extra);
        h.state_mut().found.clear();
        key(&mut h, Modifiers::ALT, Key::F7);
        wait(&mut h, "usages", |a| {
            a.goto_pending.is_none() && a.find_rx.is_none() && !a.found.is_empty()
        });
        let place = |l: &FoundLine| {
            let name = l.path.file_stem().unwrap().to_string_lossy();
            format!("{name}:{}", l.line)
        };
        h.state().found.iter().map(place).collect::<Vec<_>>().join(" ")
    };
    // from the declaration and from a use in a lambda
    assert_eq!(lines("total = limit", 1), "Steps:4 Steps:5 Steps:6");
    assert_eq!(lines("total + it", 1), "Steps:4 Steps:5 Steps:6");
    // a parameter is also used where a call names it
    assert_eq!(lines("limit: Int", 1), "Other:5 Steps:3 Steps:4");
    // the other function has its own
    assert_eq!(lines("return total", 8), "Steps:10 Steps:11");
}

/// Two objects of one interface, one inside the other, a class member of the same name, uses
/// in another file, and a file that does not parse (usages and rename of object members).
fn object_members_fixture() -> (Fixture, PathBuf, PathBuf) {
    let f = Fixture::new("objrefs");
    let file = f.path("app/src/main/java/com/demo/data/Cues.kt");
    std::fs::write(
        &file,
        "package com.demo.data\n\ninterface Sounds {\n    fun play(n: Int)\n    val level: Int\n}\n\nclass Player(val s: Sounds) {\n    fun play() = s.play(1)\n    val fake = object : Sounds {\n        override fun play(n: Int) { if (n > 0) play(n - 1) }\n        override val level: Int\n            get() = 3\n        fun /* why */ loud() = level + 1\n        fun `quiet`() = 0\n        val inner = object : Sounds {\n            override fun play(n: Int) {}\n            override val level = 0\n        }\n    }\n}\n",
    )
    .unwrap();
    std::fs::write(
        f.path("app/src/main/java/com/demo/data/Other.kt"),
        "package com.demo.data\n\nfun go(p: Player) {\n    p.play()\n    p.s.play(3)\n    println(p.s.level)\n}\nfun a(t: String) = t.zqxTone()\nfun b(t: String) = t.zqxTone()\nfun c() { fun zqxHelp() = 1; zqxHelp() }\nfun d(p: Player) = p.loud() + p.quiet()\n",
    )
    .unwrap();
    let broken = f.path("app/src/main/java/com/demo/data/Broken.kt");
    std::fs::write(
        &broken,
        "package com.demo.data\n\nfun half() { println(\n\nval odd = object : Sounds {\n    override fun play(n: Int) { play(0) }\n    override val level = 1\n}\n",
    )
    .unwrap();
    (f, file, broken)
}

/// Alt+F7 with the cursor at `needle` (+ `extra`): the found places as `File:line`.
fn object_usages(h: &mut Harness<'static, App>, path: &Path, needle: &str, extra: usize) -> String {
    open(h, path);
    place_cursor(h, needle, extra);
    h.state_mut().found.clear();
    key(h, Modifiers::ALT, Key::F7);
    wait(h, "usages", |a| a.goto_pending.is_none() && a.find_rx.is_none());
    let place = |l: &FoundLine| format!("{}:{}", l.path.file_stem().unwrap().to_string_lossy(), l.line);
    h.state().found.iter().map(place).collect::<Vec<_>>().join(" ")
}

#[test]
fn e2e_find_references_on_a_member_of_an_object_expression_lists_only_its_declaration() {
    let (f, file, broken) = object_members_fixture();
    let mut h = f.harness();
    // the override in the object: its declaration, not the outer class's `play`, not the
    // nested object's, not `p.play()` or `s.play(3)` in another file (its calls go through the
    // interface; even in the object the same word can be another symbol)
    assert_eq!(object_usages(&mut h, &file, "play(n: Int) { if", 0), "Cues:11");
    // the nested object's member, a file that does not parse, a comment before the name, a
    // backticked name with the cursor inside it (each shape: resolve's
    // `a_member_of_an_object_expression_is_only_its_declaration`; an object's `val` is a local
    // the resolver knows, as before)
    assert_eq!(object_usages(&mut h, &file, "play(n: Int) {}", 0), "Cues:17");
    assert_eq!(object_usages(&mut h, &broken, "play(n: Int) { play", 0), "Broken:6");
    assert_eq!(object_usages(&mut h, &file, "loud()", 0), "Cues:14");
    assert_eq!(object_usages(&mut h, &file, "quiet`", 0), "Cues:15");
    // a caret on a use of a name nothing declares (a library call) keeps the word search
    let other = f.path("app/src/main/java/com/demo/data/Other.kt");
    assert_eq!(object_usages(&mut h, &other, "zqxTone", 0), "Other:8 Other:9");
    // a local function in a function body is not this rule: its call is found
    assert_eq!(object_usages(&mut h, &other, "zqxHelp() = 1", 0), "Other:10 Other:10");
}

#[test]
fn e2e_find_references_on_a_member_of_an_object_expression_asks_kotlin_lsp_nothing() {
    let (f, file, _) = object_members_fixture();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py");
    // SAFETY: tests run one at a time (SERIAL)
    unsafe {
        std::env::set_var("DROID_LITE_LSP", format!("python3 {}", script.display()));
        // the first search's answer comes after the second search has started
        std::env::set_var("FAKE_LSP_REFS_DELAY", "0.4");
    }
    let mut h = f.harness();
    open(&mut h, &file);
    wait(&mut h, "lsp ready", |a| a.lsp.as_ref().is_some_and(|l| l.ready));
    // SAFETY: as above
    unsafe {
        std::env::remove_var("DROID_LITE_LSP");
        std::env::remove_var("FAKE_LSP_REFS_DELAY");
    }
    // the fake server lists every `play` of the file: an answer to an earlier search, still on
    // its way, is not merged into the object member's list either
    place_cursor(&mut h, "play() = s", 0);
    key(&mut h, Modifiers::ALT, Key::F7);
    assert_eq!(object_usages(&mut h, &file, "play(n: Int) { if", 0), "Cues:11");
    for _ in 0..30 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        h.step();
    }
    let lines: Vec<_> = h.state().found.iter().map(|l| l.line).collect();
    assert_eq!(lines, [11]);
}

#[test]
fn e2e_rename_of_a_member_of_an_object_expression_is_as_before() {
    let (f, file, _) = object_members_fixture();
    let mut h = f.harness();
    // Rename on the override is as before (this search is not its): every place of the name is
    // offered in the preview, the ones it takes for another declaration shown unticked
    open(&mut h, &file);
    place_cursor(&mut h, "play(n: Int) { if", 0);
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::R);
    for _ in 0.."play".len() {
        key(&mut h, Modifiers::NONE, Key::Backspace);
    }
    type_text(&mut h, "sound");
    key(&mut h, Modifiers::NONE, Key::Enter);
    wait(&mut h, "rename preview", |a| matches!(a.refactor, Some(refactor_ui::Refactor::Preview(_))));
    let Some(refactor_ui::Refactor::Preview(p)) = &h.state().refactor else { unreachable!() };
    let got: Vec<(String, bool)> = p.lines();
    let want = [
        ("override fun [sound](n: Int) { play(0) }", false),
        ("override fun play(n: Int) { [sound](0) }", false),
        ("fun [sound](n: Int)", false),
        ("fun [sound]() = s.play(1)", true),
        ("fun play() = s.[sound](1)", false),
        ("override fun [sound](n: Int) { if (n > 0) play(n - 1) }", true),
        ("override fun play(n: Int) { if (n > 0) [sound](n - 1) }", true),
        ("override fun [sound](n: Int) {}", true),
        ("p.[sound]()", true),
        ("p.s.[sound](3)", true),
    ];
    let want: Vec<(String, bool)> = want.iter().map(|&(l, on)| (l.to_string(), on)).collect();
    assert_eq!(got, want, "every place offered, ticked as on master");
}

#[test]
fn e2e_find_references_on_a_two_accessor_use_searches_both_accessors() {
    // r5 #7: `prefs.count++` calls the Java getter and setter; Find References from it lists the
    // explicit calls of both, once each place, and not another class's `count`
    let f = Fixture::new("refsaccessor");
    let dir = "app/src/main/java/com/demo/ui";
    std::fs::write(
        f.path(&format!("{dir}/Prefs.java")),
        "package com.demo.ui;\npublic class Prefs {\n    public int getCount() { return 0; }\n    public void setCount(int c) {}\n}\n",
    )
    .unwrap();
    std::fs::write(
        f.path(&format!("{dir}/Other.kt")),
        "package com.demo.ui\nclass Other {\n    var count = 0\n}\n",
    )
    .unwrap();
    std::fs::write(
        f.path(&format!("{dir}/Sync.kt")),
        "package com.demo.ui\nclass Sync(val prefs: Prefs, val o: Other) {\n    fun run() {\n        prefs.count++\n        prefs.getCount()\n        prefs.setCount(1)\n        o.count = 2\n    }\n}\n",
    )
    .unwrap();
    let mut h = f.harness();
    open(&mut h, &f.path(&format!("{dir}/Sync.kt")));
    place_cursor(&mut h, "count++", 1);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::G);
    wait(&mut h, "references", |a| {
        a.find_rx.is_none() && !a.found.is_empty()
    });
    let mut got: Vec<(String, usize)> = h
        .state()
        .found
        .iter()
        .map(|x| {
            (
                x.path.file_name().unwrap().to_string_lossy().into_owned(),
                x.line,
            )
        })
        .collect();
    got.sort();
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
fn e2e_find_references_on_an_accessor_pair_declared_in_two_files_searches_both() {
    // r6 #1: the getter is in the parent class, the setter in the child
    let f = Fixture::new("refspair2");
    let dir = "app/src/main/java/com/demo/ui";
    std::fs::write(
        f.path(&format!("{dir}/Base.java")),
        "package com.demo.ui;\npublic class Base {\n    public int getCount() { return 0; }\n}\n",
    )
    .unwrap();
    std::fs::write(
        f.path(&format!("{dir}/Child.java")),
        "package com.demo.ui;\npublic class Child extends Base {\n    public void setCount(int c) {}\n}\n",
    )
    .unwrap();
    std::fs::write(
        f.path(&format!("{dir}/Other.kt")),
        "package com.demo.ui\nclass Other {\n    var count = 0\n}\n",
    )
    .unwrap();
    std::fs::write(
        f.path(&format!("{dir}/Sync.kt")),
        "package com.demo.ui\nclass Sync(val c: Child, val o: Other) {\n    fun run() {\n        c.count++\n        c.getCount()\n        c.setCount(1)\n        o.count = 2\n    }\n}\n",
    )
    .unwrap();
    let mut h = f.harness();
    open(&mut h, &f.path(&format!("{dir}/Sync.kt")));
    place_cursor(&mut h, "count++", 1);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::G);
    wait(&mut h, "references", |a| {
        a.find_rx.is_none() && !a.found.is_empty()
    });
    let mut got: Vec<(String, usize)> = h
        .state()
        .found
        .iter()
        .map(|x| {
            (
                x.path.file_name().unwrap().to_string_lossy().into_owned(),
                x.line,
            )
        })
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            ("Base.java".to_string(), 3),
            ("Child.java".to_string(), 3),
            ("Sync.kt".to_string(), 4),
            ("Sync.kt".to_string(), 5),
            ("Sync.kt".to_string(), 6),
        ]
    );
    // `c.count++` is one place, read and written
    let inc: Vec<_> = h.state().found.iter().filter(|x| x.line == 4 && x.path.ends_with("Sync.kt")).collect();
    assert_eq!(inc.len(), 1);
    assert_eq!(inc[0].access, Some(crate::accessors::Access::Both));
}

#[test]
fn e2e_a_deleted_folder_called_dot_kt_leaves_the_word_index() {
    // r7 m2: only the folder `legacy.kt` is reported; its file leaves the word index
    let f = Fixture::new("gonedotkt");
    let dir = f.path("app/src/main/java/com/demo/legacy.kt");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Old.kt"), "package com.demo.legacy\nval omegaword = 1\n").unwrap();
    let mut h = f.harness();
    wait(&mut h, "the word index", |a| {
        a.xref.words.progress() == crate::words::Progress::Ready
            && a.xref.words.lock().words().files_with("omegaword").count() == 1
    });
    // only the report, the files stay: nothing but the report takes them out of the index
    let ctx = h.ctx.clone();
    h.state_mut()
        .apply_disk_changes(vec![super::disk::DiskChange::Gone(dir)], &ctx);
    wait(&mut h, "the word index forgets it", |a| {
        a.xref.words.lock().words().files_with("omegaword").count() == 0
    });
}

#[test]
fn e2e_a_folder_deleted_and_a_file_made_again_in_it_keeps_the_new_file_in_the_word_index() {
    // r10 #4: one batch, in the order of the events
    let f = Fixture::new("gonethennew");
    let dir = f.path("app/src/main/java/com/demo/legacy");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Old.kt"), "package com.demo.legacy\nval oldwordx = 1\n").unwrap();
    let new = dir.join("New.kt");
    std::fs::write(&new, "package com.demo.legacy\nval newwordx = 1\n").unwrap();
    let mut h = f.harness();
    wait(&mut h, "the word index", |a| {
        a.xref.words.progress() == crate::words::Progress::Ready
            && a.xref.words.lock().words().files_with("newwordx").count() == 1
    });
    let text = std::fs::read_to_string(&new).unwrap();
    let syms = crate::kotlin::scan_file(&new, &text);
    let ctx = h.ctx.clone();
    // the older report of the deleted folder, then the newer one of the file in it
    h.state_mut().apply_disk_changes(
        vec![
            super::disk::DiskChange::Gone(dir),
            super::disk::DiskChange::File(new.clone(), text, Some(syms)),
        ],
        &ctx,
    );
    wait(&mut h, "the new file is read again", |a| {
        let mut w = a.xref.words.lock();
        let w = w.words();
        w.files_with("newwordx").count() == 1 && w.files_with("oldwordx").count() == 0
    });
}

#[test]
fn e2e_a_deleted_file_the_project_lists_leaves_the_word_index_without_a_walk() {
    // r14 #5: a file known to be gone is removed by its path
    let f = Fixture::new("gonefile");
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    let mut h = f.harness();
    wait(&mut h, "the word index", |a| {
        a.xref.words.progress() == crate::words::Progress::Ready
            && a.xref.words.lock().words().stamp(&user).is_some()
    });
    let walks = h.state().xref.words.full_walks();
    let ctx = h.ctx.clone();
    h.state_mut()
        .apply_disk_changes(vec![super::disk::DiskChange::Gone(user.clone())], &ctx);
    wait(&mut h, "the file leaves the word index", |a| {
        a.xref.words.lock().words().stamp(&user).is_none()
    });
    assert_eq!(h.state().xref.words.full_walks(), walks, "no walk of the whole index");
}

#[test]
fn e2e_the_find_panel_shows_the_write_read_and_write_and_read_groups_of_a_property() {
    // r10 #6: what the panel draws, not only what the search finds
    let f = Fixture::new("refsgroups");
    let dir = "app/src/main/java/com/demo/ui";
    std::fs::write(
        f.path(&format!("{dir}/Prefs.java")),
        "package com.demo.ui;\npublic class Prefs {\n    public int getCount() { return 0; }\n    public void setCount(int c) {}\n}\n",
    )
    .unwrap();
    std::fs::write(
        f.path(&format!("{dir}/Sync.kt")),
        "package com.demo.ui\nclass Sync(val p: Prefs) {\n    fun run() {\n        p.count = 1\n        p.count += 1\n        val n = p.count\n    }\n}\n",
    )
    .unwrap();
    let mut h = f.harness();
    open(&mut h, &f.path(&format!("{dir}/Sync.kt")));
    place_cursor(&mut h, "count += 1", 1);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::G);
    wait(&mut h, "references", |a| {
        a.find_rx.is_none() && !a.found.is_empty()
    });
    steps(&mut h, 3);
    h.get_by_label_contains("Write (1)");
    h.get_by_label_contains("Read and write (1)");
    h.get_by_label_contains("Read (1)");
}

#[test]
fn e2e_android_studio_keymap_from_help_menu() {
    let f = Fixture::new("keymap");
    let mut h = f.harness();
    h.get_by_label("Help").click();
    steps(&mut h, 2);
    h.get_by_label("Android Studio (macOS)").click();
    steps(&mut h, 2);
    assert_eq!(h.state().keymap, Keymap::AndroidStudio);
    key(&mut h, Modifiers::COMMAND, Key::O);
    assert!(
        h.state()
            .search
            .as_ref()
            .is_some_and(|s| s.kind == SearchKind::Class),
        "⌘O is Go to class in Android Studio"
    );
    type_text(&mut h, "UserRepository");
    key(&mut h, Modifiers::NONE, Key::Enter);
    place_cursor(&mut h, "List<User>", 5);
    key(&mut h, Modifiers::COMMAND, Key::B);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("User("));
    key(&mut h, Modifiers::ALT, Key::F7);
    wait(&mut h, "usages", |a| {
        a.find_rx.is_none() && !a.found.is_empty()
    });
}

/// The CPU time this thread has used, in milliseconds.
fn thread_cpu_ms() -> u128 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid timespec to write to.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    assert_eq!(rc, 0, "the thread's CPU clock could not be read");
    ts.tv_sec as u128 * 1000 + ts.tv_nsec as u128 / 1_000_000
}

#[test]
fn e2e_bulk_disk_changes_stay_within_a_cpu_budget_per_frame() {
    let f = Fixture::new("bulk");
    let mut h = f.harness();
    // opening a project returns at once; the work happens on a worker thread
    let root = f.root.clone();
    let ctx = h.ctx.clone();
    // the window thread's own work, in CPU time: a busy machine (the other tests of the suite,
    // a build) stretches wall-clock time of a frame without making the frame do more
    let t = thread_cpu_ms();
    h.state_mut().open_project(&root, &ctx);
    let opened = thread_cpu_ms() - t;
    assert!(opened < 50, "open_project took {opened} ms of the window thread's time");
    wait(&mut h, "reopen", |a| {
        a.project.is_some() && a.indexing.is_none()
    });
    // a "git checkout" of 300 files: all show up in the index, frames stay fast
    let dir = f.path("app/src/main/java/com/demo/gen");
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..300 {
        std::fs::write(
            dir.join(format!("Gen{i}.kt")),
            format!("package com.demo.gen\nclass Gen{i}\n"),
        )
        .unwrap();
    }
    let mut worst = 0u128;
    for _ in 0..1500 {
        let t = thread_cpu_ms();
        h.step();
        worst = worst.max(thread_cpu_ms() - t);
        if (0..300).all(|i| {
            h.state()
                .index
                .read()
                .find_type(&format!("Gen{i}"))
                .is_some()
        }) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        (0..300).all(|i| h
            .state()
            .index
            .read()
            .find_type(&format!("Gen{i}"))
            .is_some()),
        "all 300 new files indexed"
    );
    // (the watchdog's own report is wall-clock time: it is the same limit, measured under load)
    assert!(
        worst < 100,
        "a frame took {worst} ms of the window thread's time while 300 files changed"
    );
    // deleting the folder drops them again
    std::fs::remove_dir_all(&dir).unwrap();
    wait(&mut h, "folder delete", |a| {
        a.index.read().find_type("Gen0").is_none()
    });
}

#[test]
fn e2e_d_a_folder_moved_in_has_its_files_indexed() {
    // the watcher names only the folder (inotify and FSEvents alike): the files already in it
    // get no event of their own
    let f = Fixture::new("movein");
    let mut h = f.harness();
    let root = f.root.clone();
    let ctx = h.ctx.clone();
    h.state_mut().open_project(&root, &ctx);
    wait(&mut h, "open", |a| a.project.is_some() && a.indexing.is_none());
    watcher_live(&mut h, &f.path("app/src/main/java/com/demo/data/User.kt"));
    let out = root.with_file_name(format!("droid-lite-e2e-movein-out-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(out.join("deep")).unwrap();
    std::fs::write(out.join("Moved.kt"), "package com.demo.moved\nclass Moved { val movedword = 1 }\n").unwrap();
    std::fs::write(out.join("deep/Deeper.kt"), "package com.demo.moved.deep\nclass Deeper\n").unwrap();
    // left out as the project's walk leaves them out, and moved in first: an ignored folder, a
    // link to a folder outside the project
    std::fs::write(root.join(".gitignore"), "gen-out/\n").unwrap();
    let ign = root.with_file_name(format!("droid-lite-e2e-movein-ign-{}", std::process::id()));
    let outside = root.with_file_name(format!("droid-lite-e2e-movein-ext-{}", std::process::id()));
    for (d, name) in [(&ign, "Ignored"), (&outside, "External")] {
        let _ = std::fs::remove_dir_all(d);
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join(format!("{name}.kt")), format!("package com.demo.x\nclass {name}\n")).unwrap();
    }
    std::fs::rename(&ign, f.path("app/src/main/java/com/demo/gen-out")).unwrap();
    std::os::unix::fs::symlink(&outside, f.path("app/src/main/java/com/demo/linked")).unwrap();
    let dir = f.path("app/src/main/java/com/demo/moved");
    std::fs::rename(&out, &dir).unwrap();
    wait(&mut h, "moved files indexed", |a| {
        let i = a.index.read();
        i.find_type("Moved").is_some() && i.find_type("Deeper").is_some()
    });
    // search and find usages read the word index
    wait(&mut h, "moved words", |a| {
        a.xref.words.progress() == crate::words::Progress::Ready
            && a.xref.words.lock().words().files_with("movedword").count() == 1
    });
    let files = &h.state().project.as_ref().unwrap().files;
    assert!(files.iter().any(|p| p.ends_with("demo/moved/Moved.kt")));
    assert!(files.iter().any(|p| p.ends_with("demo/moved/deep/Deeper.kt")));
    assert!(!files.iter().any(|p| p.ends_with("Ignored.kt") || p.ends_with("External.kt")));
    let i = h.state().index.read();
    assert!(i.find_type("Ignored").is_none() && i.find_type("External").is_none());
    drop(i);
    let _ = std::fs::remove_dir_all(&outside);
}

#[test]
fn e2e_d_a_folder_moved_in_counts_as_the_open_walk_counts_it() {
    // the project is a subfolder of a repository; the rules of the walk at open hold for a
    // folder moved in: a `.gitignore` above the project, a nested repository, a link not followed
    let f = Fixture::new("walkrules");
    let root = f.path("app");
    let java = f.path("app/src/main/java/com/demo");
    let pid = std::process::id();
    let made = |tag: &str, name: &str| {
        let d = f.root.with_file_name(format!("droid-lite-e2e-walkrules-{tag}-{pid}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(format!("{name}.kt")), format!("package com.demo.x\nclass {name}\n")).unwrap();
        d
    };
    std::fs::write(f.root.join(".gitignore"), "above-out/\n").unwrap();
    std::fs::write(root.join(".gitignore"), "nested-out/\n").unwrap();
    // a nested repository: the project's `.gitignore` does not reach into it
    std::fs::create_dir_all(java.join("lib")).unwrap();
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(java.join("lib"))
        .status()
        .unwrap();
    assert!(git.success());
    // a link to a folder outside the project, there before the project opens
    let outside = made("ext", "Placeholder");
    std::os::unix::fs::symlink(&outside, java.join("linked")).unwrap();
    let mut h = f.harness();
    let ctx = h.ctx.clone();
    h.state_mut().open_project(&root, &ctx);
    wait(&mut h, "open", |a| a.project.is_some() && a.indexing.is_none());
    watcher_live(&mut h, &java.join("data/User.kt"));
    // left out: a real folder under the link, a folder ignored above the project
    std::fs::rename(made("deep", "UnderLink"), outside.join("deep")).unwrap();
    std::fs::rename(made("above", "IgnoredAbove"), java.join("above-out")).unwrap();
    // listed: a folder in the nested repository that the outer rule names
    std::fs::rename(made("nested", "InNested"), java.join("lib/nested-out")).unwrap();
    wait(&mut h, "the nested repository's folder indexed", |a| {
        a.index.read().find_type("InNested").is_some()
    });
    // the walk itself, without the watcher: it never goes through the link
    let real = root.canonicalize().unwrap();
    let rj = real.join("src/main/java/com/demo");
    assert_eq!(crate::project::walk_only(&real, vec![rj.join("linked/deep")]).count(), 0);
    assert_eq!(
        crate::project::walk_only(&real, vec![rj.join("lib/nested-out")]).collect::<Vec<_>>(),
        vec![rj.join("lib/nested-out/InNested.kt")]
    );
    let files = &h.state().project.as_ref().unwrap().files;
    let i = h.state().index.read();
    for name in ["UnderLink", "IgnoredAbove"] {
        assert!(
            !files.iter().any(|p| p.ends_with(format!("{name}.kt"))) && i.find_type(name).is_none(),
            "{name} is left out at open, and so when moved in"
        );
    }
    drop(i);
    let _ = std::fs::remove_dir_all(&outside);
}

#[test]
fn e2e_d_a_listed_file_replaced_by_a_folder_has_the_folder_indexed() {
    // a checkout that turns `Swap.kt` into a folder `Swap.kt/`: both changes in one batch, and
    // the path itself is still listed when the batch is read
    let f = Fixture::new("swapdir");
    let swap = f.path("app/src/main/java/com/demo/Swap.kt");
    std::fs::write(&swap, "package com.demo\nclass Swap\n").unwrap();
    let mut h = f.harness();
    let root = f.root.clone();
    let ctx = h.ctx.clone();
    h.state_mut().open_project(&root, &ctx);
    wait(&mut h, "open", |a| a.project.is_some() && a.indexing.is_none());
    assert!(h.state().index.read().find_type("Swap").is_some());
    watcher_live(&mut h, &f.path("app/src/main/java/com/demo/data/User.kt"));
    let out = root.with_file_name(format!("droid-lite-e2e-swapdir-out-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("Inner.kt"), "package com.demo\nclass Inner\n").unwrap();
    std::fs::remove_file(&swap).unwrap();
    std::fs::rename(&out, &swap).unwrap();
    // no frame meanwhile: the watcher's events wait for one batch
    std::thread::sleep(Duration::from_millis(300));
    wait(&mut h, "the folder's file indexed", |a| {
        a.index.read().find_type("Inner").is_some()
    });
}

/// Go to File's hits for `q` (the dialog is closed again): their paths.
fn e_goto_file(h: &mut Harness<'static, App>, q: &str) -> Vec<PathBuf> {
    key(h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R); // Eclipse: Open Resource
    type_text(h, q);
    let v = h.state().search.as_ref().unwrap().hits.iter().map(|x| x.path.clone()).collect();
    key(h, Modifiers::NONE, Key::Escape);
    v
}

/// A fixture with files of kinds the project does not index, written before it opens.
fn e_fixture(name: &str) -> Fixture {
    let f = Fixture::new(name);
    std::fs::write(f.root.join(".gitignore"), "*.log\n").unwrap();
    std::fs::write(f.path("run.sh"), "#!/bin/sh\necho run\n").unwrap();
    std::fs::create_dir_all(f.path("db")).unwrap();
    std::fs::write(f.path("db/schema.sql"), "create table t (a int);\n").unwrap();
    std::fs::write(f.path("trace.log"), "ignored\n").unwrap();
    f
}

#[test]
fn e2e_e_go_to_file_lists_every_kind_the_open_walk_finds() {
    let f = e_fixture("eopen");
    let mut h = f.harness();
    assert_eq!(e_goto_file(&mut h, "run.sh"), [f.path("run.sh")]);
    assert_eq!(e_goto_file(&mut h, "schema"), [f.path("db/schema.sql")]);
    // `.gitignore` and hidden names count as at open
    assert!(e_goto_file(&mut h, "trace.log").is_empty());
    assert!(e_goto_file(&mut h, "gitignore").is_empty());
}

#[test]
fn e2e_e_a_file_of_another_kind_made_later_is_listed_as_the_open_walk_lists_it() {
    let f = e_fixture("elater");
    let mut h = f.harness();
    watcher_live(&mut h, &f.path("app/src/main/java/com/demo/data/User.kt"));
    std::fs::write(f.path("deploy.yml"), "on: push\n").unwrap();
    std::fs::write(f.path("later.log"), "ignored\n").unwrap();
    // a folder of assets only, moved in
    let out = f.root.with_file_name(format!("droid-lite-e2e-elater-out-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("pic.png"), [0x89u8, b'P', b'N', b'G', 0]).unwrap();
    std::fs::rename(&out, f.path("art")).unwrap();
    std::fs::remove_file(f.path("run.sh")).unwrap();
    let listed = |a: &App, q: &str| -> Vec<PathBuf> {
        a.goto_hits(SearchKind::File, q, &mut super::Wide::default()).into_iter().map(|x| x.path).collect()
    };
    wait(&mut h, "the new names listed and the deleted one gone", |a| {
        listed(a, "deploy.yml") == [f.path("deploy.yml")]
            && listed(a, "pic") == [f.path("art/pic.png")]
            && listed(a, "run.sh").is_empty()
    });
    settle(&mut h, 300);
    assert_eq!(e_goto_file(&mut h, "deploy.yml"), [f.path("deploy.yml")]);
    assert_eq!(e_goto_file(&mut h, "pic"), [f.path("art/pic.png")]);
    assert!(e_goto_file(&mut h, "later.log").is_empty(), "`.gitignore` leaves it out, as at open");
    assert!(e_goto_file(&mut h, "run.sh").is_empty());
}

#[test]
fn e2e_e_an_indexed_file_ranks_before_another_kind_on_an_equal_match() {
    let f = Fixture::new("erank");
    // the same score for `deploy`; by Android Studio's order alone `demo/deploy.yml` (fewer
    // folders, a shorter folder for `demo/`) would come first
    std::fs::create_dir_all(f.path("demo")).unwrap();
    std::fs::write(f.path("demo/deploy.yml"), "on: push\n").unwrap();
    std::fs::write(f.path("app/src/main/java/com/demo/deploy.xml"), "<a/>\n").unwrap();
    let mut h = f.harness();
    let xml = f.path("app/src/main/java/com/demo/deploy.xml");
    // the letter filter of the other kinds drops no match: case, humps, pieces, a path, `..`, a
    // star, a negation
    {
        let a = h.state();
        let p = a.project.as_ref().unwrap();
        let near = a.near();
        // past the ranker's 1000-character cut the filter reads no more than the ranker does
        let long = format!("{}z", "*".repeat(1000));
        for q in ["DEPLOY", "dpl", "loy dep", "dep loy", "demo/dpl", "x/../demo/dpl", "de*oy", "deploy.yml", "!kt", "d", &long] {
            let all = super::rank_files(q, &mut p.other.iter(), 60, false, &p.root, &near);
            let kept = super::rank_files(q, &mut super::survivors(&p.other, &p.other_letters, q), 60, false, &p.root, &near);
            let names = |v: Vec<crate::index::Hit>| v.into_iter().map(|x| (x.path, x.score)).collect::<Vec<_>>();
            assert_eq!(names(kept), names(all), "{q}");
        }
    }
    assert!(e_goto_file(&mut h, "deploy").contains(&f.path("demo/deploy.yml")));
    for q in ["deploy", "demo/deploy"] {
        let v = e_goto_file(&mut h, q);
        assert_eq!(v.iter().position(|p| *p == xml), Some(0), "{q}: {v:?}");
        assert!(v.contains(&f.path("demo/deploy.yml")), "{q}: {v:?}");
    }
    // Search Everywhere's files part too
    let v: Vec<PathBuf> = h.state().goto_hits(SearchKind::Everywhere, "deploy", &mut super::Wide::default())
        .into_iter().map(|x| x.path).filter(|p| p.file_stem().is_some_and(|s| s == "deploy")).collect();
    assert_eq!(v, [xml, f.path("demo/deploy.yml")]);
}

#[test]
fn e2e_e_choosing_a_text_file_of_another_kind_opens_it() {
    let f = e_fixture("etext");
    let mut h = f.harness();
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    type_text(&mut h, "run.sh");
    key(&mut h, Modifiers::NONE, Key::Enter);
    wait(&mut h, "run.sh opened", |a| a.tabs.get(a.active).is_some_and(|t| t.path == f.path("run.sh")));
    assert_eq!(tab(&h).text, "#!/bin/sh\necho run\n");
    assert!(!tab(&h).readonly, "a project file is not read-only");
}

#[test]
fn e2e_e_choosing_a_binary_file_shows_one_line_and_opens_nothing() {
    let f = e_fixture("ebin");
    std::fs::write(f.path("blob.bin"), [0u8, 159, 146, 150, 0, 1]).unwrap();
    std::fs::write(f.path("zeros.dat"), [0u8; 64]).unwrap();
    let mut h = f.harness();
    for (q, name) in [("blob.bin", "blob.bin"), ("zeros.dat", "zeros.dat")] {
        let tabs = h.state().tabs.len();
        key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
        type_text(&mut h, q);
        key(&mut h, Modifiers::NONE, Key::Enter);
        wait(&mut h, "the line", |a| a.status.contains("is not text"));
        assert!(h.state().status.contains(name), "{}", h.state().status);
        assert_eq!(h.state().tabs.len(), tabs);
        h.state_mut().status.clear();
    }
}

#[test]
fn e2e_e_choosing_a_very_large_file_reads_off_the_frame_and_opens_nothing() {
    let f = e_fixture("ebig");
    let big = f.path("dump.hprof");
    std::fs::File::create(&big).unwrap().set_len(9 << 20).unwrap();
    let mut h = f.harness();
    let tabs = h.state().tabs.len();
    let gate = Gate::shut(&super::hold::LOOKUP);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    type_text(&mut h, "dump.hprof");
    key(&mut h, Modifiers::NONE, Key::Enter);
    // the frame ran with the read held on its worker
    assert!(h.state().lib_reading(), "read on a worker");
    settle(&mut h, 100);
    assert_eq!(h.state().tabs.len(), tabs);
    gate.open();
    wait(&mut h, "the line", |a| a.status.contains("too large"));
    assert!(h.state().status.contains("dump.hprof"), "{}", h.state().status);
    assert_eq!(h.state().tabs.len(), tabs);
    // the same file from the window thread (Back, a tab reopened): the size is checked first
    h.state_mut().open_file(&big, None);
    assert!(h.state().status.contains("too large"));
    assert_eq!(h.state().tabs.len(), tabs);
}

#[test]
fn e2e_e_an_ignore_rule_or_a_folder_in_a_files_place_counts_later_as_at_open() {
    let f = e_fixture("eignore");
    std::fs::write(f.path("keep.cfg"), "a=1\n").unwrap();
    std::fs::write(f.path("touched.cfg"), "a=1\n").unwrap();
    let mut h = f.harness();
    watcher_live(&mut h, &f.path("app/src/main/java/com/demo/data/User.kt"));
    let listed = |a: &App, q: &str| -> Vec<PathBuf> {
        a.goto_hits(SearchKind::File, q, &mut super::Wide::default()).into_iter().map(|x| x.path).collect()
    };
    assert_eq!(listed(h.state(), "keep.cfg"), [f.path("keep.cfg")]);
    // a rule added: the files it names leave, a touched one and one not touched; a rule taken
    // away: `trace.log`, not touched, comes in
    std::fs::write(f.root.join(".gitignore"), "*.cfg\n").unwrap();
    std::fs::write(f.path("touched.cfg"), "a=2\n").unwrap();
    // a listed file replaced by a folder of the same name
    std::fs::remove_file(f.path("run.sh")).unwrap();
    std::fs::create_dir_all(f.path("run.sh")).unwrap();
    std::fs::write(f.path("run.sh/child.sql"), "select 1;\n").unwrap();
    wait(&mut h, "the lists as a new open would make them", |a| {
        listed(a, "keep.cfg").is_empty()
            && listed(a, "touched.cfg").is_empty()
            && listed(a, "trace.log") == [f.path("trace.log")]
            && listed(a, "child.sql") == [f.path("run.sh/child.sql")]
            && listed(a, "run.sh").iter().all(|p| *p != f.path("run.sh"))
    });
}

#[test]
fn e2e_e_a_tab_of_another_kind_follows_the_disk() {
    let f = e_fixture("etabdisk");
    let mut h = f.harness();
    watcher_live(&mut h, &f.path("app/src/main/java/com/demo/data/User.kt"));
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    type_text(&mut h, "run.sh");
    key(&mut h, Modifiers::NONE, Key::Enter);
    wait(&mut h, "run.sh opened", |a| a.tabs.get(a.active).is_some_and(|t| t.path == f.path("run.sh")));
    // a clean tab reloads
    std::fs::write(f.path("run.sh"), "echo two\n").unwrap();
    wait(&mut h, "reloaded", |a| a.tabs.iter().any(|t| t.path == f.path("run.sh") && t.text == "echo two\n"));
    // a tab with edits gets the changed-on-disk bar
    type_text(&mut h, "x");
    assert!(tab(&h).dirty());
    std::fs::write(f.path("run.sh"), "echo three\n").unwrap();
    wait(&mut h, "the bar", |a| a.tabs.iter().any(|t| t.path == f.path("run.sh") && t.disk_changed));
}

#[test]
fn e2e_e_a_later_choice_wins_over_a_held_read_of_another_kind() {
    let f = e_fixture("elater2");
    let big = f.path("dump.hprof");
    std::fs::File::create(&big).unwrap().set_len(9 << 20).unwrap();
    let mut h = f.harness();
    let gate = Gate::shut(&super::hold::LOOKUP);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    type_text(&mut h, "dump.hprof");
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert!(h.state().lib_reading());
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    type_text(&mut h, "UserCard.kt");
    key(&mut h, Modifiers::NONE, Key::Enter);
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    assert_eq!(tab(&h).path, card);
    gate.open();
    settle(&mut h, 1000);
    assert_eq!(tab(&h).path, card);
    assert!(!h.state().status.contains("too large"), "{}", h.state().status);
}

#[test]
fn e2e_e_one_batch_changes_the_other_list_in_order_and_at_once() {
    use super::disk::DiskChange::{Gone, Other};
    let f = Fixture::new("ebatch");
    let mut h = f.harness();
    let ctx = h.ctx.clone();
    let (x, y) = (f.path("x"), f.path("y"));
    let many: Vec<PathBuf> = (0..20_000).map(|i| f.path(&format!("art/p{i:05}.png"))).collect();
    // the fixture's own files of other kinds stay
    let mut want = h.state().project.as_ref().unwrap().other.to_vec();
    want.push(y.join("b.png"));
    want.sort();
    {
        let p = h.state_mut().project.as_mut().unwrap();
        let other = std::sync::Arc::make_mut(&mut p.other);
        other.extend(many.iter().cloned());
        other.sort();
        p.other_changed();
    }
    // an add then a delete of its folder, a delete then an add, each asset deleted by itself
    let mut batch = vec![Other(x.clone(), vec![x.join("a.png")]), Gone(x.clone()), Gone(y.clone()), Other(y.clone(), vec![y.join("b.png")])];
    batch.extend(many.iter().cloned().map(Gone));
    let t = std::time::Instant::now();
    h.state_mut().apply_disk_changes(batch, &ctx);
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    assert_eq!(*h.state().project.as_ref().unwrap().other, want);
}

#[test]
fn e2e_e_many_files_of_another_kind_rank_on_a_worker() {
    let f = Fixture::new("eworker");
    std::fs::create_dir_all(f.path("art")).unwrap();
    for i in 0..5000 {
        std::fs::write(f.path(&format!("art/u{i:04}.png")), "").unwrap();
    }
    let mut h = f.harness();
    let paths = |h: &Harness<'static, App>| -> Vec<PathBuf> {
        h.state().search.as_ref().unwrap().hits.iter().map(|x| x.path.clone()).collect()
    };
    let sync = |h: &Harness<'static, App>, q: &str| -> Vec<PathBuf> {
        h.state().goto_hits(SearchKind::File, q, &mut super::Wide::default()).into_iter().map(|x| x.path).collect()
    };
    let st = |a: &App| format!("{} | tabs {} | search {:?}", a.status, a.tabs.len(), a.search.as_ref().map(|s| (s.query.clone(), s.selected, s.other_rx.is_some(), s.keep.clone(), s.hits.len())));
    let gate = Gate::shut(&super::hold::OTHER);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    type_text(&mut h, "u");
    // the frame ran: the indexed files now, the ranking still held
    assert!(h.state().search.as_ref().unwrap().other_rx.is_some());
    assert!(paths(&h).iter().all(|p| crate::project::indexed_kind(p)) && !paths(&h).is_empty(), "{:?}", paths(&h));
    // a row the user moved to opens now, without the answer (it may push that row out)
    key(&mut h, Modifiers::NONE, Key::ArrowDown);
    let picked = paths(&h)[1].clone();
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert!(h.state().search.is_none(), "Enter on a row moved to: {}", st(h.state()));
    assert_eq!(tab(&h).path, picked, "the row moved to: {}", st(h.state()));
    gate.open();
    // after the answer the list is the one ranked here; an older query's answer is dropped
    let gate = Gate::shut(&super::hold::OTHER);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    type_text(&mut h, "u");
    type_text(&mut h, "0");
    gate.open();
    wait(&mut h, "the answer", |a| a.search.as_ref().is_some_and(|s| s.other_rx.is_none()));
    settle(&mut h, 100);
    assert_eq!(paths(&h), sync(&h, "u0"));
    assert!(paths(&h).iter().any(|p| !crate::project::indexed_kind(p)));
}

/// A fixture with 1 200 assets that match `card` loosely (ranked on the worker), `card.png` that
/// matches it best, and the indexed `UserCard.kt` between them.
fn e_cards(name: &str) -> Fixture {
    let f = Fixture::new(name);
    std::fs::create_dir_all(f.path("art")).unwrap();
    for i in 0..1200 {
        std::fs::write(f.path(&format!("art/zc_za_zr_zd_{i:04}.png")), "").unwrap();
    }
    std::fs::write(f.path("card.png"), "").unwrap();
    f
}

/// The open Go to window's hits: their paths.
fn e_hits(h: &Harness<'static, App>) -> Vec<PathBuf> {
    h.state().search.as_ref().unwrap().hits.iter().map(|x| x.path.clone()).collect()
}

/// Go to File's hits for `q` ranked here, with the window's present tabs.
fn e_sync(h: &Harness<'static, App>, q: &str) -> Vec<PathBuf> {
    h.state().goto_hits(SearchKind::File, q, &mut super::Wide::default()).into_iter().map(|x| x.path).collect()
}

/// Waits for the worker's answer of the open Go to window, then a little more.
fn e_answer(h: &mut Harness<'static, App>) {
    wait(h, "the answer", |a| a.search.as_ref().is_some_and(|s| s.other_rx.is_none()));
    settle(h, 200);
}

#[test]
fn e2e_e_a_ranking_of_an_older_list_is_not_shown() {
    let f = e_cards("estale");
    let mut h = f.harness();
    watcher_live(&mut h, &f.path("app/src/main/java/com/demo/data/User.kt"));
    let (card, b, c) = (f.path("card.png"), f.path("cardb.png"), f.path("cardc.png"));
    // renamed while the ranking is held: the answer of the older list is not shown
    let gate = Gate::shut(&super::hold::OTHER);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    type_text(&mut h, "card");
    std::fs::rename(&card, &b).unwrap();
    wait(&mut h, "cardb.png listed", |a| listed_in(a, &b));
    gate.open();
    e_answer(&mut h);
    assert!(e_hits(&h).contains(&b) && !e_hits(&h).contains(&card), "{:?}", e_hits(&h));
    // renamed again with the answer kept: the list follows
    std::fs::rename(&b, &c).unwrap();
    wait(&mut h, "cardc.png listed", |a| listed_in(a, &c));
    e_answer(&mut h);
    assert!(e_hits(&h).contains(&c) && !e_hits(&h).contains(&b), "{:?}", e_hits(&h));
    // a key and its undo do not bring back a kept answer of an older list
    std::fs::rename(&c, &card).unwrap();
    wait(&mut h, "card.png listed", |a| listed_in(a, &card));
    type_text(&mut h, "x");
    key(&mut h, Modifiers::NONE, Key::Backspace);
    e_answer(&mut h);
    assert_eq!(e_hits(&h), e_sync(&h, "card"));
}

#[test]
fn e2e_e_enter_while_the_ranking_runs_opens_the_highlighted_row() {
    let f = e_cards("eenter");
    let mut h = f.harness();
    let kt = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    let gate = Gate::shut(&super::hold::OTHER);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    type_text(&mut h, "card");
    assert!(h.state().search.as_ref().unwrap().other_rx.is_some());
    assert_eq!(e_hits(&h).first(), Some(&kt), "{:?}", e_hits(&h));
    // the highlighted row opens at once, though `card.png` would rank first
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert!(h.state().search.is_none(), "Enter opens now");
    assert_eq!(tab(&h).path, kt);
    let tabs = h.state().tabs.len();
    // the late answer changes nothing
    gate.open();
    settle(&mut h, 300);
    assert!(h.state().search.is_none());
    assert_eq!((h.state().tabs.len(), tab(&h).path.clone()), (tabs, kt));
}

#[test]
fn e2e_e_enter_on_an_empty_list_while_the_ranking_runs_does_nothing() {
    let f = e_cards("eempty");
    let mut h = f.harness();
    let tabs = h.state().tabs.len();
    let gate = Gate::shut(&super::hold::OTHER);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    // only files of other kinds match: no row until the answer
    type_text(&mut h, "zc_za");
    assert!(h.state().search.as_ref().unwrap().other_rx.is_some());
    assert!(e_hits(&h).is_empty(), "{:?}", e_hits(&h));
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert!(h.state().search.is_some(), "no row: nothing happens");
    // the answer fills the list and opens nothing by itself
    gate.open();
    e_answer(&mut h);
    assert!(!e_hits(&h).is_empty());
    assert!(h.state().search.is_some());
    assert_eq!(h.state().tabs.len(), tabs);
}

#[test]
fn e2e_e_a_moved_to_row_comes_back_when_a_new_ranking_has_it() {
    let f = e_cards("ekeep");
    let mut h = f.harness();
    watcher_live(&mut h, &f.path("app/src/main/java/com/demo/data/User.kt"));
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    type_text(&mut h, "card");
    e_answer(&mut h);
    // a file of another kind below the indexed files
    key(&mut h, Modifiers::NONE, Key::ArrowDown);
    key(&mut h, Modifiers::NONE, Key::ArrowDown);
    let picked = e_hits(&h)[2].clone();
    assert!(!crate::project::indexed_kind(&picked), "{picked:?}");
    // another file renamed while the new ranking is held: the interim list lacks the row
    let gate = Gate::shut(&super::hold::OTHER);
    let (old, new) = (f.path("art/zc_za_zr_zd_1199.png"), f.path("art/zc_za_zr_zd_1199b.png"));
    std::fs::rename(&old, &new).unwrap();
    wait(&mut h, "the rename listed", |a| listed_in(a, &new));
    steps(&mut h, 3);
    assert!(!e_hits(&h).contains(&picked), "interim list: {:?}", e_hits(&h));
    gate.open();
    e_answer(&mut h);
    let s = h.state().search.as_ref().unwrap();
    assert_eq!(s.hits[s.selected].path, picked);
}

#[test]
fn e2e_e_enter_with_an_answer_already_queued_opens_the_highlighted_row() {
    let f = e_cards("equeued");
    let mut h = f.harness();
    let kt = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    let gate = Gate::shut(&super::hold::OTHER);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    type_text(&mut h, "card");
    assert_eq!(e_hits(&h).first(), Some(&kt), "{:?}", e_hits(&h));
    assert_eq!(e_sync(&h, "card").first(), Some(&f.path("card.png")), "the answer puts card.png first");
    // the answer waits in the channel, no frame has taken it
    let (k, rx) = h.state_mut().search.as_mut().unwrap().other_rx.take().unwrap();
    gate.open();
    let hits = rx.recv_timeout(Duration::from_secs(30)).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(hits).unwrap();
    h.state_mut().search.as_mut().unwrap().other_rx = Some((k, rx));
    // Enter and the queued answer in one frame: the row highlighted before the answer opens
    // (`key` would first spend a frame on its modifiers, and that frame takes the answer)
    h.event(Event::Key { key: Key::Enter, pressed: true, modifiers: Modifiers::NONE, repeat: false, physical_key: None });
    steps(&mut h, 3);
    assert!(h.state().search.is_none(), "Enter opens");
    assert_eq!(tab(&h).path, kt);
}

/// Go to File on `card` with its answer, a file of another kind moved to, then a rename whose
/// new ranking is held: the interim list lacks the row and remembers it. The row and the gate.
fn e_kept(h: &mut Harness<'static, App>, f: &Fixture) -> (PathBuf, Gate) {
    watcher_live(h, &f.path("app/src/main/java/com/demo/data/User.kt"));
    key(h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    type_text(h, "card");
    e_answer(h);
    key(h, Modifiers::NONE, Key::ArrowDown);
    key(h, Modifiers::NONE, Key::ArrowDown);
    let picked = e_hits(h)[2].clone();
    assert!(!crate::project::indexed_kind(&picked), "{picked:?}");
    let gate = Gate::shut(&super::hold::OTHER);
    let (old, new) = (f.path("art/zc_za_zr_zd_1199.png"), f.path("art/zc_za_zr_zd_1199b.png"));
    std::fs::rename(&old, &new).unwrap();
    wait(h, "the rename listed", |a| listed_in(a, &new));
    steps(h, 3);
    let s = h.state().search.as_ref().unwrap();
    assert!(!e_hits(h).contains(&picked), "interim list: {:?}", e_hits(h));
    assert_eq!((s.keep.as_ref().map(|k| &k.0), s.selected), (Some(&picked), 0));
    (picked, gate)
}

/// After the answer: `picked` is listed below the top, and the top row is highlighted.
fn e_let_go(h: &mut Harness<'static, App>, picked: &Path) {
    e_answer(h);
    let s = h.state().search.as_ref().unwrap();
    assert!(e_hits(h).iter().position(|p| p == picked).is_some_and(|i| i > 0), "{:?}", e_hits(h));
    assert_eq!((s.selected, s.keep.is_none()), (0, true), "the moved-to row is let go");
}

#[test]
fn e2e_e_up_or_down_lets_go_of_the_moved_to_row() {
    let f = e_cards("eletgo1");
    let mut h = f.harness();
    let (picked, gate) = e_kept(&mut h, &f);
    // the user moves on (and back to the top row): the answer does not take them to the old row
    key(&mut h, Modifiers::NONE, Key::ArrowDown);
    key(&mut h, Modifiers::NONE, Key::ArrowUp);
    gate.open();
    e_let_go(&mut h, &picked);
}

#[test]
fn e2e_e_typing_lets_go_of_the_moved_to_row() {
    let f = e_cards("eletgo2");
    let mut h = f.harness();
    let (picked, gate) = e_kept(&mut h, &f);
    // a key and its undo: the same query, a new list, no old row
    type_text(&mut h, "x");
    key(&mut h, Modifiers::NONE, Key::Backspace);
    gate.open();
    e_let_go(&mut h, &picked);
}

/// Whether the open project lists `p` among its files of other kinds.
fn listed_in(a: &App, p: &Path) -> bool {
    a.project.as_ref().is_some_and(|x| x.other.binary_search(&p.to_path_buf()).is_ok())
}

#[test]
fn e2e_e_a_tab_click_or_close_ranks_the_open_list_again() {
    let f = e_cards("etabs");
    // two equal names: the one in the editor comes first, else the one with fewer folders
    std::fs::create_dir_all(f.path("deep/er")).unwrap();
    let deep = f.path("deep/er/card.png");
    std::fs::write(&deep, "").unwrap();
    let card = f.path("card.png");
    let mut h = f.harness();
    h.state_mut().open_file(&f.path("app/src/main/java/com/demo/data/User.kt"), None);
    h.state_mut().open_file(&f.path("app/src/main/java/com/demo/ui/UserCard.kt"), None);
    steps(&mut h, 3);
    // a tab clicked while the ranking is held: the list is ranked again for the new tab
    let gate = Gate::shut(&super::hold::OTHER);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    type_text(&mut h, "card");
    {
        // as a click on a tab does (`tab_bar`'s select)
        let a = h.state_mut();
        a.active = 0;
        a.nav += 1;
    }
    steps(&mut h, 3);
    gate.open();
    e_answer(&mut h);
    assert!(e_hits(&h).contains(&card), "{:?}", e_hits(&h));
    assert_eq!(e_hits(&h), e_sync(&h, "card"));
    key(&mut h, Modifiers::NONE, Key::Escape);
    // a tab closed with the answer kept: the order follows the tabs left
    h.state_mut().open_file(&deep, None);
    steps(&mut h, 3);
    assert_eq!(tab(&h).path, deep);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    type_text(&mut h, "card");
    e_answer(&mut h);
    let pos = |h: &Harness<'static, App>, p: &PathBuf| e_hits(h).iter().position(|x| x == p);
    assert!(pos(&h, &deep) < pos(&h, &card), "the one in the editor first: {:?}", e_hits(&h));
    let i = h.state().active;
    h.state_mut().close_tab(i);
    steps(&mut h, 3);
    e_answer(&mut h);
    assert!(pos(&h, &card) < pos(&h, &deep), "fewer folders first: {:?}", e_hits(&h));
    assert_eq!(e_hits(&h), e_sync(&h, "card"));
}

#[test]
fn e2e_e_search_everywhere_lists_15_files_past_46_stale_recent_files() {
    let f = Fixture::new("erecent");
    std::fs::create_dir_all(f.path("art")).unwrap();
    for i in 0..1200 {
        std::fs::write(f.path(&format!("art/u{i:04}.png")), "").unwrap();
    }
    let mut h = f.harness();
    // 50 recent files still listed but gone from the disk, first by name (`-` before digits)
    let ghosts: Vec<PathBuf> = (0..50).map(|i| f.path(&format!("art/u-{i:03}.png"))).collect();
    {
        let a = h.state_mut();
        let p = a.project.as_mut().unwrap();
        let other = std::sync::Arc::make_mut(&mut p.other);
        other.extend(ghosts.iter().cloned());
        other.sort();
        p.other_changed();
        a.recent = ghosts.clone();
    }
    let want: Vec<PathBuf> = h.state().goto_hits(SearchKind::Everywhere, "u", &mut super::Wide::default())
        .into_iter().map(|x| x.path).collect();
    let art = want.iter().filter(|p| p.starts_with(f.path("art")) && !ghosts.contains(p)).count();
    assert_eq!(art, 15, "{want:?}");
    let mut s = super::Search::new(SearchKind::Everywhere);
    s.query = "u".into();
    h.state().refresh(&mut s);
    assert!(s.other_rx.is_some(), "ranked on the worker");
    for _ in 0..1500 {
        if s.other_rx.is_none() {
            break;
        }
        h.state().poll_other(&mut s);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(s.hits.iter().map(|x| x.path.clone()).collect::<Vec<_>>(), want);
}

#[test]
fn e2e_a_project_opens_and_frames_run_while_the_word_index_is_held() {
    // r13 #9: the worker (here a thread) holds the words' lock until the window has opened a
    // project and drawn frames; the deadline only cleans up, and a window that waited for the
    // lock would let it run out
    let f = Fixture::new("gated");
    let mut h = f.harness();
    let words = h.state().xref.words.clone();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    // the holder lets go when told to; the long deadline only cleans up
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let timed_out = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let timed_out2 = timed_out.clone();
    let holder = std::thread::spawn(move || {
        let guard = words.lock();
        held_tx.send(()).unwrap();
        if release_rx.recv_timeout(Duration::from_secs(120)).is_err() {
            timed_out2.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        drop(guard);
    });
    held_rx.recv().unwrap();
    let root = f.root.clone();
    let ctx = h.ctx.clone();
    h.state_mut().open_project(&root, &ctx);
    steps(&mut h, 5);
    // and a search, which reads the files itself when it cannot have the words
    open(&mut h, &f.path("app/src/main/java/com/demo/data/User.kt"));
    place_cursor(&mut h, "class User(", 6);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::G);
    wait(&mut h, "references while the words are held", |a| {
        a.find_rx.is_none() && !a.found.is_empty()
    });
    // everything above came back while the holder still owned the lock
    release_tx.send(()).unwrap();
    holder.join().unwrap();
    assert!(
        !timed_out.load(std::sync::atomic::Ordering::SeqCst),
        "the window waited for the word index"
    );
}

#[test]
fn watchdog_reports_only_slow_frames() {
    let mut w = Watchdog::start();
    w.stage("fast", || ());
    assert!(w.finish(10).2.is_none());
    let mut w = Watchdog::start();
    w.stage("fast", || ());
    w.stage("editor", || std::thread::sleep(Duration::from_millis(120)));
    let r = w.finish(10).2.unwrap();
    assert!(r.contains("mostly editor"), "{r}");
    let mut w = Watchdog::start();
    w.stage("startup", || std::thread::sleep(Duration::from_millis(120)));
    assert!(w.finish(1).2.is_none(), "first frames are skipped");
}

const REPO_KT: &str = "package com.demo.data\n\ninterface Repo {\n    fun load(): List<User>\n}\n\nclass RealRepo : Repo {\n    override fun load(): List<User> = emptyList()\n}\n\nclass FakeRepo : Repo {\n    override fun load(): List<User> = listOf(User(\"a\", 1))\n}\n";

/// Clicks a point the way a mouse would.
fn click_at(h: &mut Harness<'static, App>, pos: egui::Pos2, button: egui::PointerButton) {
    h.event(Event::PointerMoved(pos));
    h.event(Event::PointerButton {
        pos,
        button,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    steps(h, 1);
    h.event(Event::PointerButton {
        pos,
        button,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    steps(h, 3);
}

/// The link rows above the active editor's lines: (line, texts).
/// Screen y of the middle of `line` (0-based) in the active editor, link rows included.
fn line_y(h: &Harness<'static, App>, editor: egui::Rect, line: usize) -> f32 {
    let font = egui::FontId::monospace(crate::theme::font_size());
    let row_h = h.ctx.fonts_mut(|f| f.row_height(&font));
    let rows = &tab(h)
        .cache
        .as_ref()
        .unwrap()
        .shown
        .as_ref()
        .unwrap()
        .1
        .rows;
    editor.top() + rows[line].pos.y + row_h * 0.5
}

/// The links of the active tab, as (line, full words). Usage counts arrive in the background
/// and are left out (`usage_links` reads them).
fn lenses(h: &Harness<'static, App>) -> Vec<(usize, Vec<String>)> {
    link_items(h, false)
        .into_iter()
        .map(|(l, i)| (l, i.into_iter().map(|(_, tip)| tip).collect()))
        .filter(|(_, i): &(usize, Vec<String>)| !i.is_empty())
        .collect()
}

/// (line, [(shown, full words)]) of the usage links, or of all the others.
fn link_items(h: &Harness<'static, App>, usages: bool) -> Vec<(usize, Vec<(String, String)>)> {
    tab(h)
        .annotations
        .as_ref()
        .unwrap()
        .lenses
        .iter()
        .map(|l| {
            let items = l
                .items
                .iter()
                .filter(|i| i.text.starts_with(ic::LINK_SIMPLE) == usages)
                .map(|i| (i.text.clone(), i.tip.clone()))
                .collect();
            (l.line, items)
        })
        .collect()
}

/// Clicks the link `label`; the lowest one on screen when several have it.
fn click_link(h: &mut Harness<'static, App>, label: &str, lowest: bool) {
    let rects: Vec<egui::Rect> = h.get_all_by_label(label).map(|n| n.rect()).collect();
    let r = if lowest {
        rects.iter().max_by(|a, b| a.top().total_cmp(&b.top()))
    } else {
        rects.iter().min_by(|a, b| a.top().total_cmp(&b.top()))
    };
    let p = r.unwrap_or_else(|| panic!("no link {label}")).center();
    click_at(h, p, egui::PointerButton::Primary);
}

#[test]
fn e2e_usage_counts_above_declarations() {
    let f = Fixture::new("usage-links");
    let write = |rel: &str, text: &str| std::fs::write(f.path(rel), text).unwrap();
    write(
        "app/src/main/java/com/demo/data/Dao.kt",
        "package com.demo.data\n\nclass Dao {\n    fun insert(u: User) {}\n    fun unused() {}\n}\n\nclass Cache {\n    fun insert(k: String) {}\n}\n\nopen class Base {\n    open fun close() {}\n}\n\nclass Impl : Base() {\n    override fun close() {}\n}\n",
    );
    write(
        "app/src/main/java/com/demo/data/Saver.kt",
        "package com.demo.data\n\nclass Saver(private val dao: Dao, private val cache: Cache) {\n    fun save(u: User) {\n        dao.insert(u)\n        dao.insert(u)\n        cache.insert(\"k\")\n    }\n}\n",
    );
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/data/Dao.kt"));
    wait(&mut h, "usage counts", |a| a.decl_usages.is_some());
    steps(&mut h, 3);
    let link = |n: usize, tip: &str| vec![(format!("{}  {n}", ic::LINK_SIMPLE), tip.to_string())];
    assert_eq!(
        link_items(&h, true)
            .into_iter()
            .filter(|(_, i)| !i.is_empty())
            .collect::<Vec<_>>(),
        [
            (2, link(1, "1 usage")),   // class Dao: the Saver parameter
            (3, link(2, "2 usages")),  // Dao.insert, not Cache.insert
            (4, link(0, "No usages")), // unused
            (7, link(1, "1 usage")),   // class Cache
            (8, link(1, "1 usage")),   // Cache.insert
            (11, link(1, "1 usage")),  // open class Base: Impl extends it
            (12, link(0, "No usages")),
            (15, link(0, "No usages")), // and none on Impl's override
        ]
    );
    // a click lists the places
    click_link(&mut h, "2 usages", false);
    steps(&mut h, 3);
    let s = h.state().search.as_ref().unwrap();
    assert_eq!(s.title.as_deref(), Some("Usages of insert"));
    let mut places: Vec<&str> = s.pinned.iter().map(|x| x.detail.as_str()).collect();
    places.sort();
    assert_eq!(
        places,
        [
            "app/src/main/java/com/demo/data/Saver.kt:5",
            "app/src/main/java/com/demo/data/Saver.kt:6"
        ]
    );
    key(&mut h, Modifiers::NONE, Key::Escape);
    // a new use, saved or not, is counted after the edit settles
    open(&mut h, &f.path("app/src/main/java/com/demo/data/Saver.kt"));
    steps(&mut h, 3);
    let on_class_line: Vec<_> = link_items(&h, true)
        .into_iter()
        .filter(|(l, _)| *l == 2)
        .flat_map(|(_, i)| i)
        .collect();
    assert_eq!(
        on_class_line.len(),
        1,
        "one count for `class Saver(val dao, val cache)`"
    );
    place_cursor(&mut h, "cache.insert", 0);
    type_text(&mut h, "dao.unused(); ");
    h.state_mut().settle(true);
    open(&mut h, &f.path("app/src/main/java/com/demo/data/Dao.kt"));
    wait(&mut h, "recount", |a| {
        a.decl_usages.as_ref().is_some_and(|u| {
            u.by_decl
                .get(&(Some("Dao".to_string()), "unused".to_string()))
                .is_some_and(|v| v.len() == 1)
        })
    });
}

#[test]
fn e2e_links_above_declarations_implementations_and_overrides() {
    let f = Fixture::new("gutter");
    std::fs::write(f.path("app/src/main/java/com/demo/data/Repo.kt"), REPO_KT).unwrap();
    let mut h = f.harness();
    let repo = f.path("app/src/main/java/com/demo/data/Repo.kt");
    open(&mut h, &repo);
    steps(&mut h, 3);
    // interface Repo (line 2) and its load (3): implemented in 2 classes;
    // RealRepo (6) / FakeRepo (10): implement Repo; their load (7, 11): override it
    let want = |s: &str| vec![s.to_string()];
    assert_eq!(
        lenses(&h),
        [
            (2, want("Implemented in 2 classes")),
            (3, want("Implemented in 2 classes")),
            (6, want("Implements / extends Repo")),
            (7, want("Overrides Repo.load")),
            (10, want("Implements / extends Repo")),
            (11, want("Overrides Repo.load")),
        ]
    );
    assert_eq!(
        h.get_all_by_label("Implemented in 2 classes").count(),
        2,
        "links are drawn"
    );
    // they show an icon and a count or name; the words are the hover tip
    let shown: Vec<Vec<String>> = link_items(&h, false)
        .into_iter()
        .map(|(_, i)| i.into_iter().map(|(text, _)| text).collect())
        .filter(|i: &Vec<String>| !i.is_empty())
        .collect();
    let (down, up) = (
        |s: &str| format!("{}  {s}", ic::ARROW_DOWN),
        |s: &str| format!("{}  {s}", ic::ARROW_UP),
    );
    assert_eq!(
        shown,
        [
            vec![down("2")],
            vec![down("2")],
            vec![up("Repo")],
            vec![up("Repo.load")],
            vec![up("Repo")],
            vec![up("Repo.load")],
        ]
    );
    // the links sit in their own row: the code lines below them move down
    let rows = &tab(&h)
        .cache
        .as_ref()
        .unwrap()
        .shown
        .as_ref()
        .unwrap()
        .1
        .rows;
    assert!(rows[2].pos.y - rows[1].pos.y > rows[1].pos.y - rows[0].pos.y + 5.0);
    // clicking "Implemented in 2 classes" of `interface Repo` offers both classes
    click_link(&mut h, "Implemented in 2 classes", false);
    let s = h
        .state()
        .search
        .as_ref()
        .expect("picker after clicking the icon");
    assert_eq!(s.kind, SearchKind::Pick);
    assert_eq!(s.hits.len(), 2);
    key(&mut h, Modifiers::NONE, Key::Escape);
    // clicking "Overrides load" of FakeRepo.load jumps to Repo.load
    click_link(&mut h, "Overrides Repo.load", true);
    assert!(
        tab(&h).text[tab(&h).cursor..].starts_with("load(): List<User>\n}"),
        "at the interface method"
    );
    // ⌘T on the interface name lists the implementations too (Eclipse quick hierarchy)
    place_cursor(&mut h, "interface Repo", 10);
    key(&mut h, Modifiers::COMMAND, Key::T);
    assert_eq!(h.state().search.as_ref().map(|s| s.hits.len()), Some(2));
}

#[test]
fn e2e_right_click_menu_runs_commands() {
    let f = Fixture::new("menu");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    let editor = h
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .rect();
    // right-click on line 9 (`Text(user.name)`) moves the cursor there and opens the menu
    let pos = egui::pos2(editor.left() + 120.0, line_y(&h, editor, 8));
    click_at(&mut h, pos, egui::PointerButton::Secondary);
    for label in [
        "Go to declaration",
        "Go to implementations",
        "Find references",
        "Rename",
    ] {
        h.get_by_label_contains(label);
    }
    h.get_by_label_contains("Comment / uncomment lines").click();
    steps(&mut h, 3);
    assert!(
        tab(&h).text.contains("        // Text(user.name)"),
        "{}",
        tab(&h).text
    );
}

#[test]
fn e2e_find_replace_bar() {
    let f = Fixture::new("findbar");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    key(&mut h, Modifiers::COMMAND, Key::F);
    assert!(h.state().find.is_some());
    type_text(&mut h, "User");
    steps(&mut h, 2);
    assert_eq!(
        h.state().find.as_ref().unwrap().matches.len(),
        8,
        "case-insensitive: user, User, UserCard…"
    );
    h.get_by_label("Aa").click();
    h.get_by_label("W").click();
    steps(&mut h, 2);
    assert_eq!(
        h.state().find.as_ref().unwrap().matches.len(),
        3,
        "whole word, case: import, parameter type, constructor"
    );
    key(&mut h, Modifiers::NONE, Key::Enter);
    let sel = tab(&h).selection.clone();
    assert_eq!(&tab(&h).text[sel], "User", "Enter selects the next match");
    // replace all
    let replace = h
        .get_by_role_and_label(egui::accesskit::Role::TextInput, "Replace with")
        .rect()
        .center();
    click_at(&mut h, replace, egui::PointerButton::Primary);
    type_text(&mut h, "Person");
    h.get_by_label("Replace all").click();
    steps(&mut h, 3);
    assert_eq!(tab(&h).text.matches("Person").count(), 3);
    assert!(
        tab(&h).text.contains("fun UserCard("),
        "whole word kept UserCard"
    );
    key(&mut h, Modifiers::COMMAND, Key::F); // focus the bar, then Esc closes it
    key(&mut h, Modifiers::NONE, Key::Escape);
    assert!(h.state().find.is_none());
}

#[test]
fn e2e_smart_typing_enter_and_pairs() {
    let f = Fixture::new("typing");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    place_cursor(&mut h, "        Text(user.name)", 23);
    key(&mut h, Modifiers::NONE, Key::Enter);
    type_text(&mut h, "f");
    type_text(&mut h, "(");
    assert!(
        tab(&h)
            .text
            .contains("        Text(user.name)\n        f()"),
        "{}",
        tab(&h).text
    );
    type_text(&mut h, ")");
    assert!(
        !tab(&h).text.contains("f())"),
        "typing the closer steps over it"
    );
    key(&mut h, Modifiers::NONE, Key::ArrowLeft);
    key(&mut h, Modifiers::NONE, Key::Backspace);
    assert!(
        tab(&h).text.contains("        f\n"),
        "Backspace removes the empty pair: {}",
        tab(&h).text
    );
    type_text(&mut h, " ");
    type_text(&mut h, "{");
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert!(
        tab(&h)
            .text
            .contains("        f {\n            \n        }"),
        "{}",
        tab(&h).text
    );
}

#[test]
fn e2e_cmd_hover_shows_declaration_and_usages() {
    let f = Fixture::new("hover");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    let editor = h
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .rect();
    let ctx = h.ctx.clone();
    let font = egui::FontId::monospace(crate::theme::font_size());
    let char_w = ctx.fonts_mut(|f| f.glyph_width(&font, '0'));
    // "fun UserCard(user: User" : hover the type `User` at column 20 of line 6 with ⌘ held
    let pos = egui::pos2(editor.left() + char_w * 21.5, line_y(&h, editor, 5));
    h.event(Event::PointerMoved(pos));
    h.event(Event::ModifiersChanged(Modifiers::COMMAND));
    for _ in 0..80 {
        h.step();
        if user_usages(&h).is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    steps(&mut h, 30); // tooltips appear after a short delay
    let found = user_usages(&h).expect("usages counted");
    assert_eq!(found.len(), 5, "User.kt: 2, UserCard.kt: 3");
    // the card leaves out the declaration `class User(` itself
    h.get_by_label_contains("4 usages in 2 files");
    // a usage line from the other file; the declaration line is not listed as a usage
    h.get_by_label_contains("User.kt:6");
    assert!(h.query_by_label_contains("User.kt:3").is_none());
    h.event(Event::ModifiersChanged(Modifiers::NONE));
}

#[test]
fn e2e_go_to_with_a_line_opens_the_hit_at_that_line() {
    let f = Fixture::new("gotoline");
    let mut h = f.harness();
    // ⇧⌘O: go to file at line 7, as Android Studio's `UserCard.kt:7`
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R); // Eclipse: Open Resource
    type_text(&mut h, "UserCard.kt:7");
    assert_eq!(h.state().search.as_ref().unwrap().hits[0].name, "UserCard.kt");
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(
        tab(&h).path,
        f.path("app/src/main/java/com/demo/ui/UserCard.kt")
    );
    assert_eq!(edit::line_offset(&tab(&h).text, "7:1"), Some(tab(&h).cursor));
    // ⌘O: a class at a line and column, past the class's own place
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T); // Eclipse: Open Type
    type_text(&mut h, "UsRe:3:40");
    assert_eq!(
        h.state().search.as_ref().unwrap().hits[0].name,
        "UserRepository"
    );
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(tab(&h).path, f.path("app/src/main/java/com/demo/data/User.kt"));
    assert_eq!(edit::line_offset(&tab(&h).text, "3:40"), Some(tab(&h).cursor));
    // a 0 is no line: the class opens at its own place
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "UsRe:0");
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(
        &tab(&h).text[tab(&h).cursor..tab(&h).cursor + 14],
        "UserRepository"
    );
    // ⌥⌘O: a symbol, then ⌘3 search everywhere, each at a line in another file
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::O);
    type_text(&mut h, "load(7)");
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(tab(&h).path, f.path("app/src/main/java/com/demo/data/User.kt"));
    assert_eq!(edit::line_offset(&tab(&h).text, "7:1"), Some(tab(&h).cursor));
    key(&mut h, Modifiers::COMMAND, Key::Num3);
    type_text(&mut h, "UserCard.kt:2");
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(
        tab(&h).path,
        f.path("app/src/main/java/com/demo/ui/UserCard.kt")
    );
    assert_eq!(edit::line_offset(&tab(&h).text, "2:1"), Some(tab(&h).cursor));
    // only a symbol has these letters: the symbols get the name without the line too
    key(&mut h, Modifiers::COMMAND, Key::Num3);
    type_text(&mut h, "UsRe:6:5");
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(tab(&h).path, f.path("app/src/main/java/com/demo/data/User.kt"));
    assert_eq!(edit::line_offset(&tab(&h).text, "6:5"), Some(tab(&h).cursor));
}

#[test]
fn e2e_build_shows_compile_errors_in_editor_and_problems() {
    let f = Fixture::new("build");
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    key(&mut h, Modifiers::COMMAND, Key::B); // Eclipse: Build
    wait(&mut h, "build", |a| {
        a.gradle.is_none() && !a.build_problems.is_empty()
    });
    assert!(
        h.state()
            .console
            .iter()
            .any(|l| l == "> Task :app:compileDebugKotlin")
    );
    assert_eq!(
        h.state().build_problems[&user],
        vec![(3, 40, 1, "Unresolved reference 'Intt'.".to_string())]
    );
    assert_eq!(h.state().bottom, Bottom::Problems);
    h.get_by_label("Unresolved reference 'Intt'.").click();
    steps(&mut h, 3);
    assert_eq!(tab(&h).path, user);
    assert_eq!(
        edit::line_offset(&tab(&h).text, "3:40"),
        Some(tab(&h).cursor)
    );
}

#[test]
fn e2e_git_tab_lists_changes_stage_commit_and_branch() {
    let f = Fixture::new("gitchanges");
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&f.root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    // a branch with one committed change, plus uncommitted work
    let base = String::from_utf8(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&f.root)
            .args(["branch", "--show-current"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    git(&["checkout", "-q", "-b", "feature"]);
    std::fs::write(
        f.path("app/src/main/java/com/demo/data/User.kt"),
        USER_KT.replace("var age", "val age"),
    )
    .unwrap();
    git(&["commit", "-q", "-am", "age is val"]);
    git(&["update-ref", &format!("refs/remotes/origin/{base}"), &base]); // stand-in for the remote base
    std::fs::write(
        f.path("app/src/main/java/com/demo/ui/UserCard.kt"),
        CARD_KT.replace("count", "clicks"),
    )
    .unwrap();
    std::fs::write(
        f.path("app/src/main/java/com/demo/ui/New.kt"),
        "package com.demo.ui\n",
    )
    .unwrap();
    h.get_by_label(&format!("{}  Current changes", ic::GIT_PULL_REQUEST))
        .click();
    wait(&mut h, "changes", |a| {
        a.git
            .changes
            .as_ref()
            .is_some_and(|c| c.working.len() == 2 && c.branch.len() == 1)
    });
    h.get_by_label("Uncommitted changes (2)");
    h.get_by_label("This branch");
    h.get_by_label_contains("1 files changed vs origin/");
    // a click on the name opens the file in the editor, with no diff window
    h.get_by_label("User.kt").scroll_to_me();
    steps(&mut h, 3);
    h.get_by_label("User.kt").click();
    wait(&mut h, "opened", |a| {
        a.tabs
            .get(a.active)
            .is_some_and(|t| t.path.ends_with("data/User.kt"))
    });
    assert!(h.state().commit_lines().is_none(), "no diff window");
    // "Diff" shows the diff of the branch file
    click_in_row(&mut h, "User.kt", "Diff");
    wait(&mut h, "diff", |a| {
        a.commit_lines().is_some_and(|l| {
            l.iter()
                .any(|l| l.contains("+data class User(val name: String, val age: Int)"))
        })
    });
    key(&mut h, Modifiers::NONE, Key::Escape);
    assert!(h.state().commit_lines().is_none(), "Esc closes the diff");
    steps(&mut h, 2);
    // stage one file and commit it
    h.get_by_label("UserCard.kt").scroll_to_me();
    steps(&mut h, 3);
    let row = h.get_by_label("UserCard.kt").rect();
    let stage = h
        .get_all_by_label("Stage")
        .find(|n| (n.rect().center().y - row.center().y).abs() < 4.0)
        .unwrap()
        .rect()
        .center();
    click_at(&mut h, stage, egui::PointerButton::Primary);
    wait(&mut h, "staged", |a| {
        a.git
            .changes
            .as_ref()
            .is_some_and(|c| c.working.iter().any(|w| w.staged))
    });
    h.get_by_role_and_label(egui::accesskit::Role::TextInput, "Commit message")
        .scroll_to_me();
    steps(&mut h, 3);
    let msg = h
        .get_by_role_and_label(egui::accesskit::Role::TextInput, "Commit message")
        .rect()
        .center();
    click_at(&mut h, msg, egui::PointerButton::Primary);
    type_text(&mut h, "Rename count");
    h.get_by_label("Commit staged").scroll_to_me();
    steps(&mut h, 2);
    h.get_by_label("Commit staged").click();
    wait(&mut h, "committed", |a| {
        a.git
            .changes
            .as_ref()
            .is_some_and(|c| c.working.len() == 1 && c.branch.len() == 2)
    });
    let log = String::from_utf8(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&f.root)
            .args(["log", "-1", "--format=%s"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(log.trim(), "Rename count");
}

#[test]
fn e2e_pull_request_tab_compares_with_the_picked_base() {
    let f = Fixture::new("prbase");
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&f.root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
    };
    let main = String::from_utf8(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&f.root)
            .args(["branch", "--show-current"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    git(&["update-ref", &format!("refs/remotes/origin/{main}"), &main]);
    // stacked work: `first` changes User.kt, `second` (on top of it) changes UserCard.kt
    git(&["checkout", "-q", "-b", "first"]);
    std::fs::write(
        f.path("app/src/main/java/com/demo/data/User.kt"),
        USER_KT.replace("var age", "val age"),
    )
    .unwrap();
    git(&["commit", "-q", "-am", "first PR"]);
    git(&["checkout", "-q", "-b", "second"]);
    std::fs::write(
        f.path("app/src/main/java/com/demo/ui/UserCard.kt"),
        CARD_KT.replace("count", "clicks"),
    )
    .unwrap();
    git(&["commit", "-q", "-am", "second PR"]);
    h.state_mut().branch = Some("second".into());
    h.state_mut().git.changes_stale = true;
    h.get_by_label(&format!("{}  Current changes", ic::GIT_PULL_REQUEST))
        .click();
    let files = |a: &App| a.git.changes.as_ref().map(|c| c.branch.len());
    wait(&mut h, "automatic base", |a| files(a) == Some(2));
    steps(&mut h, 2);
    h.get_by_label_contains(&format!("2 files changed vs origin/{main}"));
    // type the base branch (a PR number works the same through gh)
    let input = h
        .get_by_role_and_label(egui::accesskit::Role::TextInput, "or")
        .rect()
        .center();
    click_at(&mut h, input, egui::PointerButton::Primary);
    type_text(&mut h, "first");
    h.get_by_label("Use").click();
    wait(&mut h, "picked base", |a| {
        files(a) == Some(1) && a.git.changes.as_ref().unwrap().base.as_deref() == Some("first")
    });
    steps(&mut h, 2);
    h.get_by_label("UserCard.kt");
    h.get_by_label_contains("1 files changed vs first");
    assert!(
        h.query_by_label("User.kt").is_none(),
        "the base PR's file is not listed"
    );
    let saved = std::fs::read_to_string(f.config.join("settings.json")).unwrap();
    assert!(saved.contains(r#"\tsecond": "first""#), "{saved}");
    // an unknown base says so and falls back to the automatic base
    let input = h
        .get_by_role_and_label(egui::accesskit::Role::TextInput, "or")
        .rect()
        .center();
    click_at(&mut h, input, egui::PointerButton::Primary);
    type_text(&mut h, "no-such-branch");
    h.get_by_label("Use").click();
    wait(&mut h, "bad base", |a| {
        a.git
            .changes
            .as_ref()
            .is_some_and(|c| c.base_error.is_some())
    });
    steps(&mut h, 2);
    h.get_by_label_contains("no-such-branch not found: using the automatic base");
    assert_eq!(files(h.state()), Some(2));
    // dim bars: what this branch changed since its parent; nothing is uncommitted
    let bars = |a: &App| {
        let g = &a.tabs[a.active].git;
        g.branch_hunks
            .as_ref()
            .map(|v| v.len())
            .zip(g.hunks.as_ref().map(|v| v.len()))
    };
    h.state_mut()
        .open_file(&f.path("app/src/main/java/com/demo/ui/UserCard.kt"), None);
    wait(&mut h, "branch bars", |a| bars(a) == Some((1, 0)));
    // automatic base: User.kt (changed in the parent PR) is part of the branch
    h.state_mut()
        .open_file(&f.path("app/src/main/java/com/demo/data/User.kt"), None);
    wait(&mut h, "parent's change vs the automatic base", |a| {
        bars(a) == Some((1, 0))
    });
    // with the parent branch set, only this PR's work has bars
    let input = h
        .get_by_role_and_label(egui::accesskit::Role::TextInput, "or")
        .rect()
        .center();
    click_at(&mut h, input, egui::PointerButton::Primary);
    type_text(&mut h, "first");
    h.get_by_label("Use").click();
    wait(&mut h, "no bars for the parent's change", |a| {
        bars(a) == Some((0, 0))
    });
    // an uncommitted edit adds a bright bar on top
    {
        let t = h
            .state_mut()
            .tabs
            .iter_mut()
            .find(|t| t.path.ends_with("User.kt"))
            .unwrap();
        t.text = t.text.replace("class UserRepository", "class UserStore");
        t.mark_edited();
    }
    wait(&mut h, "bright and dim bars", |a| bars(a) == Some((1, 1)));
}

/// Clicks the button `button` in the row of the label `row` (the first such row).
fn click_in_row(h: &mut Harness<'static, App>, row: &str, button: &str) {
    h.get_all_by_label(row).next().unwrap().scroll_to_me();
    steps(h, 2);
    let y = h.get_all_by_label(row).next().unwrap().rect().center().y;
    let at = h
        .get_all_by_label(button)
        .find(|n| (n.rect().center().y - y).abs() < 4.0)
        .unwrap_or_else(|| panic!("no {button} in the {row} row"))
        .rect()
        .center();
    click_at(h, at, egui::PointerButton::Primary);
    steps(h, 2);
}

#[test]
fn e2e_revert_each_file() {
    let f = Fixture::new("revert");
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&f.root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
    };
    let main = String::from_utf8(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&f.root)
            .args(["branch", "--show-current"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    git(&["update-ref", &format!("refs/remotes/origin/{main}"), &main]);
    git(&["checkout", "-q", "-b", "feature"]);
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    let new = f.path("app/src/main/java/com/demo/ui/New.kt");
    std::fs::write(&card, CARD_KT.replace("count", "clicks")).unwrap();
    git(&["commit", "-q", "-am", "clicks"]);
    std::fs::write(&user, USER_KT.replace("var age", "val age")).unwrap();
    std::fs::write(&new, "package com.demo.ui\n").unwrap();
    h.state_mut().branch = Some("feature".into());
    h.state_mut().git.changes_stale = true;
    h.get_by_label(&format!("{}  Current changes", ic::GIT_PULL_REQUEST))
        .click();
    let counts = |a: &App| {
        a.git
            .changes
            .as_ref()
            .map(|c| (c.branch.len(), c.working.len()))
    };
    wait(&mut h, "changes", |a| counts(a) == Some((1, 2)));
    steps(&mut h, 2);
    // Revert asks first; No keeps the file
    click_in_row(&mut h, "New.kt", "Revert");
    h.get_by_label("Discard?");
    click_in_row(&mut h, "New.kt", "No");
    assert!(new.exists() && h.query_by_label("Discard?").is_none());
    // an untracked file is deleted
    click_in_row(&mut h, "New.kt", "Revert");
    click_in_row(&mut h, "New.kt", "Yes");
    assert!(!new.exists());
    // a changed file goes back to the last commit
    wait(&mut h, "untracked gone", |a| counts(a) == Some((1, 1)));
    steps(&mut h, 2);
    click_in_row(&mut h, "User.kt", "Revert");
    click_in_row(&mut h, "User.kt", "Yes");
    assert_eq!(std::fs::read_to_string(&user).unwrap(), USER_KT);
    // a PR file goes back to the base version, as an uncommitted change
    wait(&mut h, "working clean", |a| counts(a) == Some((1, 0)));
    steps(&mut h, 2);
    click_in_row(&mut h, "UserCard.kt", "Revert");
    click_in_row(&mut h, "UserCard.kt", "Yes");
    assert_eq!(std::fs::read_to_string(&card).unwrap(), CARD_KT);
    wait(&mut h, "base version", |a| counts(a) == Some((1, 1)));
    let log = std::process::Command::new("git")
        .arg("-C")
        .arg(&f.root)
        .args(["log", "-1", "--format=%s"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&log.stdout).trim(),
        "clicks",
        "commits stay"
    );
}

#[test]
fn e2e_ctrl_and_cmd_click_open_the_declaration() {
    let f = Fixture::new("ctrlclick");
    let mut h = f.harness();
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    for mods in [Modifiers::CTRL, Modifiers::COMMAND] {
        open(&mut h, &card);
        let editor = h
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .rect();
        let ctx = h.ctx.clone();
        let font = egui::FontId::monospace(crate::theme::font_size());
        let char_w = ctx.fonts_mut(|f| f.glyph_width(&font, '0'));
        // the type `User` in "fun UserCard(user: User, …)" on line 6
        let pos = egui::pos2(editor.left() + char_w * 21.5, line_y(&h, editor, 5));
        h.event(Event::ModifiersChanged(mods));
        h.event(Event::PointerMoved(pos));
        steps(&mut h, 2);
        h.event(Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: mods,
        });
        steps(&mut h, 1);
        h.event(Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: mods,
        });
        steps(&mut h, 3);
        h.event(Event::ModifiersChanged(Modifiers::NONE));
        steps(&mut h, 2);
        assert_eq!(tab(&h).path, user, "{mods:?}-click on `User` opens User.kt");
        assert!(
            tab(&h).text[tab(&h).cursor..].starts_with("User("),
            "{mods:?}: cursor on the declaration"
        );
    }
}

#[test]
fn e2e_session_restore_history_autosave_and_settings() {
    let f = Fixture::new("comfort");
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    {
        let mut h = f.harness();
        open(&mut h, &user);
        open(&mut h, &card);
        place_cursor(&mut h, "Column(", 0);
        h.state_mut().save_session(true);
    }
    // a new window on the same project reopens both tabs, the cursor where it was
    let mut h = f.harness();
    wait(&mut h, "session", |a| a.tabs.len() == 2);
    assert_eq!(tab(&h).path, card);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("Column("));
    // edits saved twice: two versions in local history
    type_text(&mut h, "// one\n");
    key(&mut h, Modifiers::COMMAND, Key::S);
    type_text(&mut h, "// two\n");
    key(&mut h, Modifiers::COMMAND, Key::S);
    h.state_mut().wait_saves();
    let versions = comfort::history(&card);
    assert_eq!(versions.len(), 2, "the original and the first save");
    assert_eq!(std::fs::read_to_string(&versions[1].file).unwrap(), CARD_KT);
    // the History window restores the original into the editor
    h.state_mut().history_for = Some(card.clone());
    steps(&mut h, 3);
    h.get_by_label_contains("Local history: UserCard.kt");
    let restore = h
        .get_all_by_label("Restore")
        .last()
        .unwrap()
        .rect()
        .center();
    // typing not saved yet, which the restore replaces, is kept as a new version first (after
    // the watcher saw the save: a late event would mark the edited tab as changed on disk)
    watcher_live(&mut h, &card);
    steps(&mut h, 3);
    let a = h.state().active;
    h.state_mut().tabs[a].text.push_str("// three\n");
    let typed = tab(&h).text.clone();
    click_at(&mut h, restore, egui::PointerButton::Primary);
    assert_eq!(tab(&h).text, CARD_KT);
    assert!(tab(&h).dirty(), "restored text waits for ⌘S");
    assert_eq!(newest_version(&card), Some(typed));
    // Revert (the bar's button) drops the restored text; it is kept too
    h.state_mut().revert();
    assert!(!tab(&h).dirty());
    assert_eq!(newest_version(&card), Some(CARD_KT.to_string()));
    h.state_mut().tabs[a].text = CARD_KT.into();
    // auto-save when the window loses focus
    h.input_mut().focused = true;
    steps(&mut h, 2);
    h.input_mut().focused = false; // the user switches to another app
    steps(&mut h, 3);
    h.state_mut().wait_saves();
    assert_eq!(
        std::fs::read_to_string(&card).unwrap(),
        CARD_KT,
        "auto-saved"
    );
    assert!(!tab(&h).dirty());
    h.input_mut().focused = true;
    steps(&mut h, 2);
    // ⌘, Settings: the light theme applies at once and is saved
    key(&mut h, Modifiers::COMMAND, Key::Comma);
    assert!(h.state().show_settings, "⌘, opens Settings");
    h.get_by_label("Light").click();
    steps(&mut h, 2);
    assert!(h.state().settings.light, "the Light option is chosen");
    steps(&mut h, 3);
    assert!(std::ptr::eq(crate::theme::t(), &crate::theme::LIGHT));
    let saved = std::fs::read_to_string(f.config.join("settings.json")).unwrap();
    assert!(saved.contains("\"light\": true"), "{saved}");
}

#[test]
fn e2e_android_resources_catalog_and_swatches() {
    let f = Fixture::new("android");
    let w = |rel: &str, text: &str| {
        let p = f.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    w(
        "app/src/main/res/values/strings.xml",
        "<resources>\n    <string name=\"app_name\">Shop</string>\n</resources>\n",
    );
    w(
        "app/src/main/res/values/colors.xml",
        "<resources>\n    <color name=\"brand\">#6200EE</color>\n</resources>\n",
    );
    w(
        "app/src/main/res/values-night/colors.xml",
        "<resources>\n    <color name=\"brand\">#BB86FC</color>\n</resources>\n",
    );
    w(
        "app/src/main/res/layout/main.xml",
        "<TextView android:id=\"@+id/title\" android:text=\"@string/app_name\"/>\n",
    );
    w(
        "gradle/libs.versions.toml",
        "[versions]\ncore = \"1.13\"\n\n[libraries]\nandroidx-core-ktx = { module = \"androidx.core:core-ktx\", version.ref = \"core\" }\n",
    );
    w(
        "app/build.gradle.kts",
        "plugins { id(\"com.android.application\") }\ndependencies {\n    implementation(libs.androidx.core.ktx)\n}\n",
    );
    w(
        "app/src/main/java/com/demo/ui/Res.kt",
        "package com.demo.ui\n\nfun res() {\n    val name = stringResource(R.string.app_name)\n    val brand = colorResource(R.color.brand)\n    val purple = Color(0xFF6200EE)\n}\n",
    );
    let mut h = f.harness();
    wait(&mut h, "resources", |a| a.res.len() >= 3);
    let res_kt = f.path("app/src/main/java/com/demo/ui/Res.kt");
    open(&mut h, &res_kt);
    steps(&mut h, 3);
    // swatches on the R.color line and the Color(0x…) line
    let sw: Vec<usize> = tab(&h)
        .annotations
        .as_ref()
        .unwrap()
        .swatches
        .iter()
        .map(|(l, _)| *l)
        .collect();
    assert_eq!(sw, vec![4, 5]);
    // F3 on R.string.app_name opens strings.xml at the name
    place_cursor(&mut h, "app_name)", 2);
    key(&mut h, Modifiers::NONE, Key::F3);
    assert!(tab(&h).path.ends_with("values/strings.xml"));
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("app_name\""));
    // R.color.brand exists twice (default and night): a picker
    open(&mut h, &res_kt);
    place_cursor(&mut h, "brand)", 1);
    key(&mut h, Modifiers::NONE, Key::F3);
    assert_eq!(h.state().search.as_ref().map(|s| s.hits.len()), Some(2));
    key(&mut h, Modifiers::NONE, Key::Escape);
    // XML: @string/app_name in a layout
    open(&mut h, &f.path("app/src/main/res/layout/main.xml"));
    place_cursor(&mut h, "@string/app_name", 10);
    key(&mut h, Modifiers::NONE, Key::F3);
    assert!(tab(&h).path.ends_with("values/strings.xml"));
    // the catalog: libs.androidx.core.ktx in the build script
    open(&mut h, &f.path("app/build.gradle.kts"));
    place_cursor(&mut h, "core.ktx", 1);
    key(&mut h, Modifiers::NONE, Key::F3);
    assert!(tab(&h).path.ends_with("gradle/libs.versions.toml"));
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("androidx-core-ktx = "));
    // ⌘-hover on R.string.app_name shows its value
    open(&mut h, &res_kt);
    let editor = h
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .rect();
    let ctx = h.ctx.clone();
    let font = egui::FontId::monospace(crate::theme::font_size());
    let char_w = ctx.fonts_mut(|f| f.glyph_width(&font, '0'));
    let col = "    val name = stringResource(R.string.".len() as f32 + 2.0;
    let pos = egui::pos2(editor.left() + char_w * col, line_y(&h, editor, 3));
    h.event(Event::ModifiersChanged(Modifiers::COMMAND));
    h.event(Event::PointerMoved(pos));
    steps(&mut h, 30);
    h.get_by_label_contains("default:  Shop");
    h.event(Event::ModifiersChanged(Modifiers::NONE));
}

#[test]
fn e2e_go_to_orders_items_of_one_name_as_android_studio() {
    let f = Fixture::new("samename");
    let home = f.config.join("gradle-home");
    if !crate::libs::tests::fake_cache(&home) {
        eprintln!("no javac: skipped");
        return;
    }
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_GRADLE_HOME", &home) };
    std::fs::create_dir_all(f.path("gradle")).unwrap();
    std::fs::write(
        f.path("gradle/libs.versions.toml"),
        "[libraries]\ndemo-ui = { module = \"demo.lib:ui\", version = \"1.0\" }\n",
    )
    .unwrap();
    let write = |rel: &str, text: &str| {
        std::fs::create_dir_all(f.path(rel).parent().unwrap()).unwrap();
        std::fs::write(f.path(rel), text).unwrap();
    };
    write("app/src/main/java/com/demo/ui/Mod.kt", "package com.demo.ui\n\nclass Modifier\n");
    // `ı` folds to `i` as in Java's `compareToIgnoreCase`: before `é` (the paths say the other)
    write("app/src/main/java/com/demo/ui/Qz.kt", "package com.demo.ui\n\nclass Q\u{131}\n");
    write("app/src/main/java/com/demo/ui/Qa.kt", "package com.demo.ui\n\nclass Q\u{e9}\n");
    // the name written as the query first, before the name order (`q`: `qZé` before `QAé`)
    write("app/src/main/java/com/demo/ui/Qc.kt", "package com.demo.ui\n\nclass qZ\u{e9}\n");
    // names equal but for case: `QaA` here, the library has `Qaa`; `QBa` here, after the
    // library's `Qaa` without case
    write("app/src/main/java/com/demo/ui/Qe.kt", "package com.demo.ui\n\nclass QaA\n");
    write("app/src/main/java/com/demo/ui/Qf.kt", "package com.demo.ui\n\nclass QBa\n");
    // `AKnob` here, the library has `Knob`: the higher score first, across the parts
    write("app/src/main/java/com/demo/ui/Knob.kt", "package com.demo.ui\n\nclass AKnob\n");
    // `wZé` and `WAé` here, the library has `WAé` alone
    write("app/src/main/java/com/demo/ui/Wa.kt", "package com.demo.ui\n\nclass wZ\u{e9}\n");
    write("app/src/main/java/com/demo/ui/Wb.kt", "package com.demo.ui\n\nclass WA\u{e9}\n");
    // `yZé` here, the library has `YAé`; `Rı` here, the library has `Ré`
    write("app/src/main/java/com/demo/ui/Ra.kt", "package com.demo.ui\n\nclass R\u{131}\n");
    // `Knobs` here and a `Knob` of another package: worse matches of `ui.Knob` than the library's
    write("app/src/main/java/com/demo/ui/Knobs.kt", "package com.demo.ui\n\nclass Knobs\n");
    write("app/src/main/java/com/demo/ui/extra/Knob.kt", "package com.demo.ui.extra\n\nclass Knob\n");
    write("app/src/main/java/com/demo/ui/Ya.kt", "package com.demo.ui\n\nclass yZ\u{e9}\n");
    // a `Modifier` of another package
    let extra = "package com.demo.ui.extra\n\nclass Modifier\n";
    write("app/src/main/java/com/demo/ui/extra/Modifier.kt", extra);
    let members =
        "package com.demo.ui\n\nclass Box {\n    fun qZ\u{e9}() {}\n    fun QA\u{e9}() {}\n}\n";
    write("app/src/main/java/com/demo/ui/Box.kt", members);
    write("app/src/main/java/com/demo/ui/Qb.kt", "package com.demo.ui\n\nclass QA\u{e9}\n");
    for d in ["a/b/c", "a/b", "m", "m-n", "z"] {
        write(&format!("docs/{d}/notes.txt"), "");
    }
    let more = ["docs/a/b/nota.md", "docs/notb.md", "docs/notc.md", "docs/a/b/notc.kt"];
    let na = ["docs/y/na.txt", "docs/x/nB.txt"];
    // and outside ASCII: `néa` before `nÉb`
    let na_wide = ["docs/y/n\u{e9}a.txt", "docs/x/n\u{c9}b.txt"];
    let more = more.into_iter().chain(["notd.txt", "docs/notd.txt"]).chain(na).chain(na_wide);
    // Java's string order (UTF-16): `😀` before the fullwidth `ａ`, in the name and in the path
    let wide = ["docs/a/n\u{1f600}\u{ff21}.txt", "docs/z/n\u{ff21}\u{1f600}.txt"];
    let wide_dir = ["docs/\u{1f600}/notf.txt", "docs/\u{ff41}/notf.txt"];
    let more = more.chain(wide).chain(wide_dir);
    let app = ["data", "ui"].map(|d| format!("app/src/main/java/com/demo/{d}/notes.txt"));
    for p in more.chain(app.iter().map(String::as_str)) {
        write(p, "");
    }
    // the app's build file names the set `freeDebug`: a source root
    let build = "plugins { id(\"com.android.application\") }\n";
    let build = format!("{build}dependencies {{ freeDebugImplementation(\"x:y:1\") }}\n");
    write("app/build.gradle.kts", &build);
    for p in ["app/src/main/java/a/fd.txt", "app/src/freeDebug/java/z/fd.txt"] {
        write(p, "");
    }
    write("app/src/freeDebug/java/editor/Here.kt", "package editor\n");
    // a module with a Groovy build file only, which names the set `paidRelease`
    let settings = "rootProject.name = \"Demo\"\ninclude(\":app\")\ninclude(\":lib\")\n";
    write("settings.gradle.kts", &format!("{settings}include(\":both\")\n"));
    write("lib/build.gradle", "dependencies { paidReleaseImplementation 'x:y:1' }\n");
    for p in ["lib/src/main/java/a/pr.txt", "lib/src/paidRelease/java/z/pr.txt"] {
        write(p, "");
    }
    write("lib/src/paidRelease/java/editor/There.kt", "package editor\n");
    // a module with both build files: the Kotlin one is read, and it does not name `paidRelease`
    write("both/build.gradle.kts", "plugins { id(\"com.android.library\") }\n");
    write("both/build.gradle", "dependencies { paidReleaseImplementation 'x:y:1' }\n");
    for p in ["both/src/main/java/a/bp.txt", "both/src/paidRelease/java/z/bp.txt"] {
        write(p, "");
    }
    write("both/src/paidRelease/java/editor/Both.kt", "package editor\n");
    // no build file at the root: a file outside the modules is still the root module's
    std::fs::remove_file(f.path("build.gradle.kts")).unwrap();
    write("app/nf.txt", "");
    write("docs/nf.txt", "");
    let mut h = f.harness();
    // no font here has `😀`: a box, as in the app
    h.ctx.set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
    wait(&mut h, "libraries", |a| a.libs.artifacts == 2);
    let paths = |h: &Harness<'static, App>| -> Vec<PathBuf> {
        let s = h.state().search.as_ref().unwrap();
        s.hits.iter().map(|x| x.path.clone()).collect()
    };
    // ⇧⌘R (Eclipse: Open Resource): files of one name, fewer folders first, then by the path as
    // a string (`m-n/` before `m/`)
    let files = |h: &mut Harness<'static, App>, q: &str| {
        key(h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
        type_text(h, q);
        let v = paths(h);
        key(h, Modifiers::NONE, Key::Escape);
        v
    };
    let [data, ui] = app.map(|p| f.path(&p));
    let docs = |d: &[&str]| -> Vec<PathBuf> {
        d.iter().map(|d| f.path(&format!("docs/{d}/notes.txt"))).collect()
    };
    let mut want: Vec<_> = docs(&["m-n", "m", "z", "a/b", "a/b/c"]);
    want.extend([data.clone(), ui.clone()]);
    assert_eq!(files(&mut h, "notes"), want);
    // equal scores: by the name without its extension before the folders
    assert_eq!(files(&mut h, "not")[..2], [f.path("docs/a/b/nota.md"), f.path("docs/notb.md")]);
    // one name without the extension: by the folders, not by the extension (`kt` before `md`),
    // also in Search Everywhere (⌘3) among the symbols
    // a file at the root has as many folders as one a folder down (IntelliJ's parent `/`)
    let notd = [f.path("docs/notd.txt"), f.path("notd.txt")];
    let v: Vec<_> = files(&mut h, "notd").into_iter().filter(|p| notd.contains(p)).collect();
    assert_eq!(v, notd);
    let nf = [f.path("app/nf.txt"), f.path("docs/nf.txt")];
    let v: Vec<_> = files(&mut h, "nf").into_iter().filter(|p| nf.contains(p)).collect();
    assert_eq!(v, nf);
    // the name without its extension in lower case: `na` before `nB` (the path the other way)
    let pick = |h: &mut Harness<'static, App>, q: &str, of: &[&str]| -> Vec<PathBuf> {
        let of: Vec<_> = of.iter().map(|p| f.path(p)).collect();
        files(h, q).into_iter().filter(|p| of.contains(p)).collect()
    };
    assert_eq!(pick(&mut h, "n", &na), na.map(|p| f.path(p)));
    assert_eq!(pick(&mut h, "n", &na_wide), na_wide.map(|p| f.path(p)));
    assert_eq!(pick(&mut h, "n", &wide), wide.map(|p| f.path(p)));
    assert_eq!(pick(&mut h, "notf", &wide_dir), wide_dir.map(|p| f.path(p)));
    let notc = [f.path("docs/notc.md"), f.path("docs/a/b/notc.kt")];
    assert_eq!(files(&mut h, "notc"), notc);
    key(&mut h, Modifiers::COMMAND, Key::Num3);
    type_text(&mut h, "notc");
    let v: Vec<_> = paths(&h).into_iter().filter(|p| notc.contains(p)).collect();
    assert_eq!(v, notc);
    key(&mut h, Modifiers::NONE, Key::Escape);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "Q");
    let names = |h: &Harness<'static, App>, q: &[&str]| -> Vec<String> {
        let s = h.state().search.as_ref().unwrap();
        let v = s.hits.iter().map(|x| x.name.clone());
        v.filter(|n| q.contains(&n.as_str())).collect()
    };
    assert_eq!(names(&h, &["Q\u{131}", "Q\u{e9}"]), ["Q\u{131}", "Q\u{e9}"]);
    key(&mut h, Modifiers::NONE, Key::Escape);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "q");
    assert_eq!(names(&h, &["qZ\u{e9}", "QA\u{e9}"]), ["qZ\u{e9}", "QA\u{e9}"]);
    key(&mut h, Modifiers::NONE, Key::Escape);
    // also for the short name of a qualified query
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "ui.q");
    assert_eq!(names(&h, &["qZ\u{e9}", "QA\u{e9}"]), ["qZ\u{e9}", "QA\u{e9}"]);
    key(&mut h, Modifiers::NONE, Key::Escape);
    // and for a member query (`Box#q`, Go to Symbol)
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::O);
    type_text(&mut h, "Box#q");
    assert_eq!(names(&h, &["qZ\u{e9}", "QA\u{e9}"]), ["qZ\u{e9}", "QA\u{e9}"]);
    key(&mut h, Modifiers::NONE, Key::Escape);
    // Go to Class, Symbol and Search Everywhere
    let windows = [
        (Modifiers::COMMAND | Modifiers::SHIFT, Key::T),
        (Modifiers::COMMAND | Modifiers::ALT, Key::O),
        (Modifiers::COMMAND, Key::Num3),
    ];
    // the window's key twice (library items too): the project's `Modifier` and the library's
    let modifiers = |h: &mut Harness<'static, App>, w: usize| {
        key(h, windows[w].0, windows[w].1);
        type_text(h, "Modifier");
        if !h.state().search.as_ref().unwrap().wide.on {
            key(h, windows[w].0, windows[w].1);
        }
        let s = h.state().search.as_ref().unwrap();
        let v: Vec<_> = s.hits.iter().filter(|x| x.name == "Modifier").map(|x| x.path.clone()).collect();
        key(h, Modifiers::NONE, Key::Escape);
        v
    };
    // no file in the editor: as Android Studio with no context, the library's first
    for w in 0..3 {
        let v = modifiers(&mut h, w);
        assert!(!v[0].starts_with(&f.root) && v[1].starts_with(&f.root), "window {w}: {v:?}");
    }
    // the name written as the query first across the parts: the project's `yZé` before the
    // library's `YAé`, in each window, also for the name of a qualified query
    for (w, q) in [(0, "y"), (1, "y"), (2, "y"), (0, "ui.y"), (1, "ui.y")] {
        key(&mut h, windows[w].0, windows[w].1);
        type_text(&mut h, q);
        if !h.state().search.as_ref().unwrap().wide.on {
            key(&mut h, windows[w].0, windows[w].1);
        }
        assert_eq!(names(&h, &["yZ\u{e9}", "YA\u{e9}"]), ["yZ\u{e9}", "YA\u{e9}"], "window {w}: {q}");
        key(&mut h, Modifiers::NONE, Key::Escape);
    }
    // across the parts the names compare as Java's `compareToIgnoreCase`: `ı` as `i`, before `é`
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "R");
    if !h.state().search.as_ref().unwrap().wide.on {
        key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    }
    assert_eq!(names(&h, &["R\u{131}", "R\u{e9}"]), ["R\u{131}", "R\u{e9}"]);
    key(&mut h, Modifiers::NONE, Key::Escape);
    // a qualified query gives one name other scores in the parts: the list stays by score
    for q in ["ui.Knob", "ui.Modifier"] {
        key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
        type_text(&mut h, q);
        if !h.state().search.as_ref().unwrap().wide.on {
            key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
        }
        let s = h.state().search.as_ref().unwrap();
        let v: Vec<_> = s.hits.iter().map(|x| (x.name.clone(), x.score, x.path.starts_with(&f.root))).collect();
        assert!(v.windows(2).all(|w| w[0].1 >= w[1].1), "{q}: {v:?}");
        key(&mut h, Modifiers::NONE, Key::Escape);
    }
    // a library item in the project's folder is still no module's (no file: the same, as null)
    {
        let near = h.state().near();
        assert_eq!(near(&f.path("app/libs/x.jar!/a/B.java"))[3], 2);
        assert_eq!(super::libs_ui::hit_near(&f.path("app/libs/x.jar"), &near)[3], 2);
        // but Go to File lists a jar of the project as the project's: as the file beside it
        let wrapper = |e: &str| near(&f.path(&format!("gradle/wrapper/gradle-wrapper.{e}")))[3];
        assert_eq!(wrapper("jar"), wrapper("properties"));
        assert_eq!(wrapper("jar"), 1);
    }
    // a project folder whose name ends in `!` is the project's (module 1 with no file)
    assert_eq!(h.state().near()(&f.path("app/src/main/java/z!/notes.txt"))[3], 1);
    // but of names equal but for case, by the name first: the project's `QaA` before the
    // library's `Qaa`
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "Q");
    if !h.state().search.as_ref().unwrap().wide.on {
        key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    }
    assert_eq!(names(&h, &["QaA", "Qaa"]), ["QaA", "Qaa"]);
    assert_eq!(names(&h, &["Qaa", "QBa"]), ["Qaa", "QBa"]);
    key(&mut h, Modifiers::NONE, Key::Escape);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "Knob");
    if !h.state().search.as_ref().unwrap().wide.on {
        key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    }
    assert_eq!(names(&h, &["Knob", "AKnob"]), ["Knob", "Knob", "AKnob"]);
    key(&mut h, Modifiers::NONE, Key::Escape);
    // two library `Card`s: the one with its source first (`demo.zed`), before the name order
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "Card");
    if !h.state().search.as_ref().unwrap().wide.on {
        key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    }
    let s = h.state().search.as_ref().unwrap();
    let cards: Vec<_> = s.hits.iter().filter(|x| x.name == "Card").map(|x| x.path.to_string_lossy().contains("sources")).collect();
    assert_eq!(cards, [true, false]);
    key(&mut h, Modifiers::NONE, Key::Escape);
    // one name: by the qualified name without case with no tab (`ui.extra.Modifier` before
    // `ui.Modifier`: `e` before `m`), the open file first, in Go to Class, Symbol and Search
    // Everywhere
    let modifier = |h: &mut Harness<'static, App>, w: usize| {
        key(h, windows[w].0, windows[w].1);
        type_text(h, "Modifier");
        let s = h.state().search.as_ref().unwrap();
        let v = s.hits.iter().filter(|x| x.name == "Modifier").map(|x| x.path.clone());
        let v: Vec<_> = v.collect();
        key(h, Modifiers::NONE, Key::Escape);
        v
    };
    let extra = f.path("app/src/main/java/com/demo/ui/extra/Modifier.kt");
    let ui_mod = f.path("app/src/main/java/com/demo/ui/Mod.kt");
    for w in 0..3 {
        assert_eq!(modifier(&mut h, w), [extra.clone(), ui_mod.clone()], "window {w}");
    }
    h.state_mut().open_file(&ui_mod, None);
    steps(&mut h, 2);
    for w in 0..3 {
        assert_eq!(modifier(&mut h, w), [ui_mod.clone(), extra.clone()], "window {w}");
    }
    // a file of the project in the editor: the project's first
    h.state_mut().open_file(&f.path("app/src/main/java/com/demo/data/User.kt"), None);
    steps(&mut h, 2);
    for w in 0..3 {
        let v = modifiers(&mut h, w);
        assert!(v[0].starts_with(&f.root) && !v[2].starts_with(&f.root), "window {w}: {v:?}");
    }
    // an exact qualified match before one of a higher nearness: the library's `demo.ui.Modifier`
    // before the project's `com.demo.ui.extra.Modifier`
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "ui.Modifier");
    if !h.state().search.as_ref().unwrap().wide.on {
        key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    }
    let v = paths(&h);
    let extra = f.path("app/src/main/java/com/demo/ui/extra/Modifier.kt");
    assert!(!v[1].starts_with(&f.root) && v[2] == extra, "{v:?}");
    key(&mut h, Modifiers::NONE, Key::Escape);
    // of one name, the open project copy before the library's (`q`: `qZé` first)
    h.state_mut().open_file(&f.path("app/src/main/java/com/demo/ui/Qb.kt"), None);
    steps(&mut h, 2);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "q");
    if !h.state().search.as_ref().unwrap().wide.on {
        key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    }
    let s = h.state().search.as_ref().unwrap();
    let q = ["qZ\u{e9}", "QA\u{e9}"];
    let v: Vec<_> = s.hits.iter().filter(|x| q.contains(&x.name.as_str())).collect();
    let v: Vec<_> = v.iter().map(|x| (x.name.as_str(), x.path.starts_with(&f.root))).collect();
    // the library's own order (`qZé` before `QAé`) kept, each name together
    let want = [(q[0], true), (q[0], false), (q[1], true), (q[1], false)];
    assert_eq!(v, want);
    key(&mut h, Modifiers::NONE, Key::Escape);
    // `wZé` first (written as the query is), then `WAé`: the project's before the library's (nearer)
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "w");
    if !h.state().search.as_ref().unwrap().wide.on {
        key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    }
    let s = h.state().search.as_ref().unwrap();
    let w = ["wZ\u{e9}", "WA\u{e9}"];
    let v: Vec<_> = s.hits.iter().filter(|x| w.contains(&x.name.as_str())).collect();
    let v: Vec<_> = v.iter().map(|x| (x.name.as_str(), x.path.starts_with(&f.root))).collect();
    assert_eq!(v, [(w[0], true), (w[1], true), (w[1], false)]);
    key(&mut h, Modifiers::NONE, Key::Escape);
    // the file in the same folder as the editor's first, before one in its source root (`ui`
    // after `data` by path)
    h.state_mut().open_file(&f.path("app/src/main/java/com/demo/ui/UserCard.kt"), None);
    steps(&mut h, 2);
    assert_eq!(files(&mut h, "notes")[..2], [ui.clone(), data.clone()]);
    for d in ["z", "a/b/c"] {
        h.state_mut().open_file(&f.path(&format!("docs/{d}/notes.txt")), None);
        steps(&mut h, 2);
    }
    // the editor's file, then the other open tab, then by module, folders and path
    let mut want: Vec<_> = docs(&["a/b/c", "z", "m-n", "m", "a/b"]);
    want.extend([data, ui]);
    assert_eq!(files(&mut h, "notes"), want);
    // ⌘E (Recent files) keeps the last opened first, where Go to File's order (both open, fewer
    // folders) gives `z` first
    h.state_mut().open_file(&f.path("app/src/main/java/com/demo/data/User.kt"), None);
    steps(&mut h, 2);
    key(&mut h, Modifiers::COMMAND, Key::E);
    type_text(&mut h, "notes");
    assert_eq!(paths(&h), [f.path("docs/a/b/c/notes.txt"), f.path("docs/z/notes.txt")]);
    key(&mut h, Modifiers::NONE, Key::Escape);
    let open = [f.path("docs/z/notes.txt"), f.path("docs/a/b/c/notes.txt")];
    assert_eq!(files(&mut h, "notes")[..2], open);
    // a file in the editor's source root of the set `freeDebug` first
    h.state_mut().open_file(&f.path("app/src/freeDebug/java/editor/Here.kt"), None);
    steps(&mut h, 2);
    let fd = [f.path("app/src/freeDebug/java/z/fd.txt"), f.path("app/src/main/java/a/fd.txt")];
    let v: Vec<_> = files(&mut h, "fd").into_iter().filter(|p| fd.contains(p)).collect();
    assert_eq!(v, fd);
    // and of the set `paidRelease`, named in a Groovy build file
    h.state_mut().open_file(&f.path("lib/src/paidRelease/java/editor/There.kt"), None);
    steps(&mut h, 2);
    let pr = [f.path("lib/src/paidRelease/java/z/pr.txt"), f.path("lib/src/main/java/a/pr.txt")];
    let v: Vec<_> = files(&mut h, "pr").into_iter().filter(|p| pr.contains(p)).collect();
    assert_eq!(v, pr);
    // but not when the module's Kotlin build file (read first) does not name it: main first
    h.state_mut().open_file(&f.path("both/src/paidRelease/java/editor/Both.kt"), None);
    steps(&mut h, 2);
    let bp = [f.path("both/src/main/java/a/bp.txt"), f.path("both/src/paidRelease/java/z/bp.txt")];
    let v: Vec<_> = files(&mut h, "bp").into_iter().filter(|p| bp.contains(p)).collect();
    assert_eq!(v, bp);
}

#[test]
fn e2e_go_to_lists_library_items_only_when_the_project_has_none_or_on_a_second_press() {
    let f = Fixture::new("libsfirst");
    let home = f.config.join("gradle-home");
    if !crate::libs::tests::fake_cache(&home) {
        eprintln!("no javac: skipped");
        return;
    }
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_GRADLE_HOME", &home) };
    std::fs::create_dir_all(f.path("gradle")).unwrap();
    std::fs::write(
        f.path("gradle/libs.versions.toml"),
        "[libraries]\ndemo-ui = { module = \"demo.lib:ui\", version = \"1.0\" }\n",
    )
    .unwrap();
    std::fs::write(
        f.path("app/src/main/java/com/demo/ui/Chain.kt"),
        "package com.demo.ui\n\nclass ModifierChain\n",
    )
    .unwrap();
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 2);
    let names = |h: &Harness<'static, App>| -> Vec<String> {
        let s = h.state().search.as_ref().unwrap();
        s.hits.iter().map(|x| x.name.clone()).collect()
    };
    let wide = |h: &Harness<'static, App>| h.state().search.as_ref().unwrap().wide.on;
    // the sign of the state, as Android Studio's checkbox in the window
    let checked = |h: &Harness<'static, App>| {
        let node = h.get_by_label("Include non-project items");
        let toggled = egui_kittest::kittest::NodeT::accesskit_node(&node).toggled();
        toggled == Some(egui::accesskit::Toggled::True)
    };
    // ⇧⌘T: the project has a match, so the library's `Modifier` is not listed
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "Modifier");
    let project_only = |h: &Harness<'static, App>| {
        let n = names(h);
        let has = |x: &str| n.iter().any(|y| y == x);
        assert!(has("ModifierChain") && !has("Modifier"), "{n:?}");
    };
    project_only(&h);
    assert!(!checked(&h));
    // the same shortcut again: library items too, the query kept; once more: project only
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    assert_eq!(h.state().search.as_ref().unwrap().query, "Modifier");
    assert_eq!(names(&h)[0], "Modifier", "{:?}", names(&h));
    assert!(names(&h).contains(&"ModifierChain".to_string()));
    assert!(checked(&h));
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    project_only(&h);
    assert!(!checked(&h));
    // a click on the checkbox is the same choice by hand
    h.get_by_label("Include non-project items").click();
    h.step();
    // the rows of the click's own frame already list the library item
    assert!(h.query_by_label("Modifier").is_some());
    steps(&mut h, 2);
    assert!(wide(&h) && checked(&h) && names(&h)[0] == "Modifier", "{:?}", names(&h));
    // Escape: the next window starts with project items only, and says so
    key(&mut h, Modifiers::NONE, Key::Escape);
    assert!(h.state().search.is_none());
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    assert!(!checked(&h));
    // a click in a fresh window is itself a choice by hand: nothing switches by itself after it
    h.get_by_label("Include non-project items").click();
    steps(&mut h, 3);
    assert!(checked(&h) && h.state().search.as_ref().unwrap().wide.by_hand);
    key(&mut h, Modifiers::NONE, Key::Escape);
    // ⌥⌘O turned on and off by hand stays off: a name only the library has is not listed
    for _ in 0..3 {
        key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::O);
    }
    type_text(&mut h, "CoreBu");
    assert!(!wide(&h) && names(&h).is_empty(), "{:?}", names(&h));
    key(&mut h, Modifiers::NONE, Key::Escape);
    // ⌥⌘O: nothing in the project, so the library items come by themselves ...
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::O);
    assert!(!wide(&h));
    type_text(&mut h, "Repo");
    assert!(!wide(&h) && !names(&h).contains(&"Repo".to_string()), "{:?}", names(&h));
    h.state_mut().search.as_mut().unwrap().query.clear();
    type_text(&mut h, "CoreBu");
    assert!(wide(&h) && checked(&h));
    assert!(names(&h).contains(&"CoreButton".to_string()), "{:?}", names(&h));
    // ... and stay while the query holds that text ...
    type_text(&mut h, "t");
    let s = h.state().search.as_ref().unwrap();
    assert!(s.wide.on && s.wide.not_found.as_deref() == Some("CoreBu"));
    // ... and go when it does not
    h.state_mut().search.as_mut().unwrap().query.clear();
    type_text(&mut h, "User");
    assert!(!wide(&h));
    assert!(names(&h).iter().any(|n| n.starts_with("User")), "{:?}", names(&h));
    // an empty query never turns them on
    h.state_mut().search.as_mut().unwrap().query.clear();
    h.state_mut().search.as_mut().unwrap().stale = true;
    steps(&mut h, 3);
    assert!(!wide(&h));
    key(&mut h, Modifiers::NONE, Key::Escape);
    // ⌘3 search everywhere: the same rule
    key(&mut h, Modifiers::COMMAND, Key::Num3);
    type_text(&mut h, "Modifier");
    assert!(!names(&h).contains(&"Modifier".to_string()), "{:?}", names(&h));
    key(&mut h, Modifiers::COMMAND, Key::Num3);
    assert!(names(&h).contains(&"Modifier".to_string()), "{:?}", names(&h));
    // that choice by hand holds for the next Go to window, as for Android Studio's tabs
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "Modifier");
    assert!(names(&h).contains(&"Modifier".to_string()), "{:?}", names(&h));
    assert!(h.state().search.as_ref().unwrap().wide.by_hand);
    // ... and for the one after it; each window then keeps its own choice, the query kept
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::O);
    type_text(&mut h, "CoreBu");
    assert!(names(&h).contains(&"CoreButton".to_string()), "{:?}", names(&h));
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::O);
    assert_eq!(h.state().search.as_ref().unwrap().query, "CoreBu");
    assert!(!wide(&h) && names(&h).is_empty(), "{:?}", names(&h));
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    assert!(wide(&h));
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::O);
    assert!(!wide(&h));
    key(&mut h, Modifiers::NONE, Key::Escape);
    // Backspace, then the shortcut (kittest runs each in its own frame): Backspace ends the
    // automatic switch, so the shortcut turns the library items on
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "ModifierX");
    assert!(wide(&h));
    h.key_press_modifiers(Modifiers::NONE, Key::Backspace);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    assert_eq!(h.state().search.as_ref().unwrap().query, "Modifier");
    assert!(wide(&h) && names(&h).contains(&"Modifier".to_string()), "{:?}", names(&h));
    key(&mut h, Modifiers::NONE, Key::Escape);
    // a visit to Search Everywhere that changes nothing keeps the other windows' choices
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    assert!(wide(&h));
    key(&mut h, Modifiers::COMMAND, Key::Num3);
    assert!(!wide(&h));
    // ... and Search Everywhere asks the class part with Class's choice: library classes only
    type_text(&mut h, "Modifier");
    assert!(names(&h).contains(&"Modifier".to_string()), "{:?}", names(&h));
    {
        let s = h.state_mut().search.as_mut().unwrap();
        s.query = "CoreBu".into();
        s.stale = true;
    }
    steps(&mut h, 3);
    assert!(!names(&h).contains(&"CoreButton".to_string()), "{:?}", names(&h));
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    assert!(wide(&h));
    key(&mut h, Modifiers::NONE, Key::Escape);
    // a second press counts in its own frame, before a switch in the next one
    key(&mut h, Modifiers::COMMAND, Key::Num3);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num3);
    steps(&mut h, 1);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    assert!(wide(&h));
    key(&mut h, Modifiers::NONE, Key::Escape);
    // a window turned on by itself keeps that state after a choice by hand in another one
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "ModifierX");
    assert!(wide(&h));
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    assert!(!wide(&h));
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    assert!(wide(&h));
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    assert!(!wide(&h));
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    assert!(wide(&h));
    key(&mut h, Modifiers::NONE, Key::Escape);
    // the text that found nothing counts as Java counts it (UTF-16 units); one unit goes at the
    // next change; the text must be in the query, not only at its start
    let not_found = |h: &Harness<'static, App>| {
        h.state().search.as_ref().unwrap().wide.not_found.clone()
    };
    let set = |h: &mut Harness<'static, App>, q: &str| {
        let s = h.state_mut().search.as_mut().unwrap();
        s.query = q.to_string();
        s.stale = true;
        steps(h, 3);
    };
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::O);
    type_text(&mut h, "Z");
    assert_eq!(not_found(&h).as_deref(), Some("Z"));
    type_text(&mut h, "Z");
    assert_eq!(not_found(&h).as_deref(), Some("ZZ"));
    set(&mut h, "\u{1F600}");
    set(&mut h, "\u{1F600}x");
    assert_eq!(not_found(&h).as_deref(), Some("\u{1F600}"));
    set(&mut h, "CoreBu");
    set(&mut h, "xCoreBut");
    assert_eq!(not_found(&h).as_deref(), Some("CoreBu"));
    key(&mut h, Modifiers::NONE, Key::Escape);
    // a second press with the text unchanged turns off what one letter turned on
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::O);
    type_text(&mut h, "Z");
    assert!(wide(&h));
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::O);
    assert!(!wide(&h));
    set(&mut h, "CoreBu");
    assert!(names(&h).is_empty(), "{:?}", names(&h));
    key(&mut h, Modifiers::NONE, Key::Escape);
    // ⌘3: a project with no hit turns it on here too; a `/command ` at the start is not the text
    key(&mut h, Modifiers::COMMAND, Key::Num3);
    type_text(&mut h, "CoreBu");
    assert!(wide(&h));
    set(&mut h, "/zzzz");
    assert!(!wide(&h));
    set(&mut h, "/x CoreBu");
    assert_eq!(not_found(&h).as_deref(), Some("CoreBu"));
    key(&mut h, Modifiers::NONE, Key::Escape);
    // double Shift opens Search Everywhere; double Shift again turns the library items on
    let shift = |h: &mut Harness<'static, App>| {
        for m in [Modifiers::SHIFT, Modifiers::NONE] {
            h.event(Event::ModifiersChanged(m));
            steps(h, 1);
        }
    };
    shift(&mut h);
    shift(&mut h);
    assert_eq!(h.state().search.as_ref().unwrap().kind, SearchKind::Everywhere);
    type_text(&mut h, "Modifier");
    assert!(!wide(&h) && !names(&h).contains(&"Modifier".to_string()), "{:?}", names(&h));
    shift(&mut h);
    shift(&mut h);
    assert_eq!(h.state().search.as_ref().unwrap().query, "Modifier");
    assert!(wide(&h) && names(&h).contains(&"Modifier".to_string()), "{:?}", names(&h));
    key(&mut h, Modifiers::NONE, Key::Escape);
    // Symbol's choice by hand: Search Everywhere's library part lists functions too
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::O);
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::O);
    key(&mut h, Modifiers::COMMAND, Key::Num3);
    type_text(&mut h, "CoreBu");
    assert!(!wide(&h) && names(&h).contains(&"CoreButton".to_string()), "{:?}", names(&h));
}

#[test]
fn e2e_library_classes_search_completion_and_sources() {
    let f = Fixture::new("libs");
    let home = f.config.join("gradle-home");
    if !crate::libs::tests::fake_cache(&home) {
        eprintln!("no javac: skipped");
        return;
    }
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_GRADLE_HOME", &home) };
    std::fs::create_dir_all(f.path("gradle")).unwrap();
    std::fs::write(
        f.path("gradle/libs.versions.toml"),
        "[libraries]\ndemo-ui = { module = \"demo.lib:ui\", version = \"1.0\" }\n",
    )
    .unwrap();
    std::fs::write(
        f.path("app/src/main/java/com/demo/ui/Lib.kt"),
        "package com.demo.ui\n\n@Composable\nfun Screen(repo: Repo) {\n    Text(\"hi\")\n}\n",
    )
    .unwrap();
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    wait(&mut h, "libraries", |a| a.libs.artifacts == 2);
    // ⇧⌘T finds a library interface
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "Modifier");
    let hit = h
        .state()
        .search
        .as_ref()
        .unwrap()
        .hits
        .first()
        .cloned()
        .expect("a hit");
    assert!(
        hit.detail.contains("demo.ui") && hit.detail.contains("demo.lib:ui-android"),
        "{}",
        hit.detail
    );
    key(&mut h, Modifiers::NONE, Key::Escape);
    // completion offers a library composable with its import
    let lib_kt = f.path("app/src/main/java/com/demo/ui/Lib.kt");
    open(&mut h, &lib_kt);
    place_cursor(&mut h, "Text(\"hi\")", "Text(\"hi\")".len());
    key(&mut h, Modifiers::NONE, Key::Enter);
    type_text(&mut h, "CoreBu");
    let c = h.state().completion.as_ref().expect("completion");
    let item = c
        .items
        .iter()
        .find(|i| i.label == "CoreButton")
        .expect("CoreButton offered");
    assert_eq!(item.import.as_deref(), Some("demo.core.CoreButton"));
    key(&mut h, Modifiers::NONE, Key::Escape);
    // the UI tree knows Text is a library composable
    place_cursor(&mut h, "Text(", 0);
    steps(&mut h, 3);
    assert_eq!(
        h.state()
            .compose_view
            .as_ref()
            .unwrap()
            .tree
            .iter()
            .map(|n| n.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Text"]
    );
    // F3 on a library type with sources opens them read-only
    place_cursor(&mut h, "repo: Repo", 6);
    key(&mut h, Modifiers::NONE, Key::F3);
    assert!(
        crate::libs::is_archive_path(&tab(&h).path),
        "{}",
        tab(&h).path.display()
    );
    assert!(tab(&h).text.contains("interface Repo") && tab(&h).readonly);
    type_text(&mut h, "x");
    assert!(!tab(&h).dirty(), "typing does not change a library file");
    key(&mut h, Modifiers::COMMAND, Key::S);
    assert_eq!(h.state().status, "Library sources are read-only");
    // F3 on a library function without sources explains it
    key(&mut h, Modifiers::COMMAND, Key::OpenBracket);
    place_cursor(&mut h, "Text(", 1);
    key(&mut h, Modifiers::NONE, Key::F3);
    assert!(
        h.state().status.contains("no sources"),
        "{}",
        h.state().status
    );
}

#[test]
fn e2e_a_single_library_hit_opens_at_its_declaration_not_at_the_top() {
    let f = Fixture::new("libdecl");
    let home = f.config.join("gradle-home");
    if !crate::libs::tests::fake_cache(&home) {
        eprintln!("no javac: skipped");
        return;
    }
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_GRADLE_HOME", &home) };
    std::fs::create_dir_all(f.path("gradle")).unwrap();
    std::fs::write(
        f.path("gradle/libs.versions.toml"),
        "[libraries]\ndemo-ui = { module = \"demo.lib:ui\", version = \"1.0\" }\n",
    )
    .unwrap();
    let use_kt = f.path("app/src/main/java/com/demo/ui/Use.kt");
    std::fs::write(&use_kt, "package com.demo.ui\n\nfun show(repo: Repo, card: Card) {\n    CoreButton()\n}\n").unwrap();
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 2);
    let at_decl = |h: &Harness<'static, App>, decl: &str, name: &str| {
        let t = tab(h);
        assert!(crate::libs::is_archive_path(&t.path), "{}", t.path.display());
        let want = t.text.find(decl).unwrap() + decl.find(name).unwrap();
        assert_eq!(t.cursor, want, "{}", t.path.display());
    };
    // F3 on a library class with one indexed hit: at `interface Repo`, not line 1
    open(&mut h, &use_kt);
    place_cursor(&mut h, "repo: Repo", 6);
    key(&mut h, Modifiers::NONE, Key::F3);
    wait(&mut h, "Repo.kt", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/core/Repo.kt"));
    at_decl(&h, "interface Repo", "Repo");
    // F3 on a library function: at its `fun`
    key(&mut h, Modifiers::COMMAND, Key::OpenBracket);
    place_cursor(&mut h, "CoreButton()", 1);
    key(&mut h, Modifiers::NONE, Key::F3);
    steps(&mut h, 2);
    at_decl(&h, "fun CoreButton", "CoreButton");
    // two libraries declare Card: the picker's item with sources opens at its declaration
    key(&mut h, Modifiers::COMMAND, Key::OpenBracket);
    place_cursor(&mut h, "card: Card", 7);
    key(&mut h, Modifiers::NONE, Key::F3);
    let s = h.state_mut().search.as_mut().expect("the libraries picker");
    s.selected = s.hits.iter().position(|x| x.path.to_string_lossy().ends_with("Card.kt")).expect("Card.kt listed");
    key(&mut h, Modifiers::NONE, Key::Enter);
    wait(&mut h, "Card.kt", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/zed/Card.kt"));
    at_decl(&h, "class Card", "Card");
    // ⇧⌘T twice (with non-project items: the project has UserRepository): a chosen library
    // item opens at its declaration too
    key(&mut h, Modifiers::COMMAND, Key::OpenBracket);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "Repo");
    let s = h.state_mut().search.as_mut().unwrap();
    let names: Vec<_> = s.hits.iter().map(|x| x.name.clone()).collect();
    s.selected = names.iter().position(|x| x == "Repo").unwrap_or_else(|| panic!("Repo not in {names:?}"));
    key(&mut h, Modifiers::NONE, Key::Enter);
    wait(&mut h, "Repo.kt", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/core/Repo.kt"));
    at_decl(&h, "interface Repo", "Repo");
}

#[test]
fn e2e_change_bars_show_and_revert_uncommitted_lines() {
    let f = Fixture::new("bars");
    let mut h = f.harness();
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &card);
    // modify line 7, add a line after line 9, delete line 13 (`@Preview`)
    let edited = CARD_KT
        .replace(
            "val count = mutableStateOf(0)",
            "val count = remember { mutableStateOf(0) }",
        )
        .replace(
            "        Text(user.name)\n",
            "        Text(user.name)\n        Spacer()\n",
        )
        .replace("@Preview\n", "");
    {
        let t = h.state_mut().tabs.last_mut().unwrap();
        t.text = edited.clone();
        t.mark_edited();
    }
    wait(&mut h, "bars", |a| {
        a.tabs[a.active]
            .git
            .hunks
            .as_ref()
            .is_some_and(|v| v.len() == 3)
    });
    let hunks = tab(&h).git.hunks.clone().unwrap();
    assert_eq!(
        hunks
            .iter()
            .map(|x| (x.kind(), x.new_start))
            .collect::<Vec<_>>(),
        vec![('M', 6), ('A', 9), ('D', 13)]
    );
    // the tree knows the file is modified once saved
    key(&mut h, Modifiers::COMMAND, Key::S);
    wait(&mut h, "status", |a| {
        a.git.changes.as_ref().is_some_and(|c| {
            c.working
                .iter()
                .any(|w| w.path.ends_with("UserCard.kt") && w.code == 'M')
        })
    });
    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        steps(&mut h, 3);
        h.render()
            .unwrap()
            .save(Path::new(&dir).join("e2e-bars.png"))
            .unwrap();
    }
    // click the blue bar of line 7: it goes back to HEAD
    let editor = h
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .rect();
    let ctx = h.ctx.clone();
    let font = egui::FontId::monospace(crate::theme::font_size());
    let row_h = ctx.fonts_mut(|f| f.row_height(&font));
    click_at(
        &mut h,
        egui::pos2(editor.left() - 4.5, editor.top() + row_h * 6.5),
        egui::PointerButton::Primary,
    );
    assert!(
        tab(&h).text.contains("    val count = mutableStateOf(0)\n"),
        "{}",
        tab(&h).text
    );
    assert!(
        tab(&h).text.contains("Spacer()"),
        "only that change is reverted"
    );
    wait(&mut h, "bars after revert", |a| {
        a.tabs[a.active]
            .git
            .hunks
            .as_ref()
            .is_some_and(|v| v.len() == 2)
    });
}

/// Files for the usages tests: a Compose-navigation style extension function and its callers.
fn write_destination(f: &Fixture) -> (PathBuf, PathBuf) {
    let dest = f.path("app/src/main/java/com/demo/ui/StartCardDestination.kt");
    let host = f.path("app/src/main/java/com/demo/ui/StartCardFragment.kt");
    std::fs::write(
        &dest,
        "package com.demo.ui\n\ninternal fun NavGraphBuilder.startCardDestination(\n    onBack: () -> Unit,\n) {\n}\n",
    )
    .unwrap();
    std::fs::write(
        &host,
        "package com.demo.ui\n\nimport com.demo.ui.startCardDestination\n\nfun graph(b: NavGraphBuilder) {\n    b.startCardDestination(onBack = {})\n}\n",
    )
    .unwrap();
    (dest, host)
}

/// ⌘-clicks the name at (column, row) of the open editor.
fn cmd_click_at(h: &mut Harness<'static, App>, col: f32, row: f32) {
    let editor = h
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .rect();
    let ctx = h.ctx.clone();
    let font = egui::FontId::monospace(crate::theme::font_size());
    let (row_h, char_w) = ctx.fonts_mut(|f| (f.row_height(&font), f.glyph_width(&font, '0')));
    let pos = egui::pos2(editor.left() + char_w * col, editor.top() + row_h * row);
    let mods = Modifiers::COMMAND;
    h.event(Event::ModifiersChanged(mods));
    h.event(Event::PointerMoved(pos));
    steps(h, 2);
    for pressed in [true, false] {
        h.event(Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: mods,
        });
        steps(h, 1);
    }
    h.event(Event::ModifiersChanged(Modifiers::NONE));
}

#[test]
fn e2e_cmd_click_on_a_declaration_shows_a_usages_dropdown() {
    let f = Fixture::new("declusages");
    let (dest, host) = write_destination(&f);
    let mut h = f.harness();
    open(&mut h, &dest);
    let bottom = h.state().bottom;
    // `startCardDestination` in "internal fun NavGraphBuilder.startCardDestination(" on line 3
    cmd_click_at(&mut h, 33.5, 2.5);
    wait(&mut h, "usages", |a| {
        a.find_rx.is_none() && !a.found.is_empty()
    });
    steps(&mut h, 3);
    assert!(
        h.state().usages_popup.is_some(),
        "the dropdown stays open after the click"
    );
    assert_eq!(tab(&h).path, dest, "the declaration stays open");
    assert_eq!(
        h.state().bottom,
        bottom,
        "the Find panel is not forced open"
    );
    // import and call, not the declaration
    h.get_by_label_contains("Usages of `startCardDestination`  2 in 1 files");
    h.get_by_label_contains("StartCardFragment.kt:6");
    assert!(
        h.query_by_label_contains("StartCardDestination.kt:3")
            .is_none()
    );
    // ↓ then Enter opens the second row: the call
    key(&mut h, Modifiers::NONE, Key::ArrowDown);
    key(&mut h, Modifiers::NONE, Key::Enter);
    steps(&mut h, 3);
    assert!(h.state().usages_popup.is_none());
    assert_eq!(tab(&h).path, host);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("startCardDestination(onBack"));
    assert!(
        tab(&h).text.contains("b.startCardDestination"),
        "the editor text is unchanged"
    );

    // Esc closes it; the footer link opens the Find panel
    open(&mut h, &dest);
    cmd_click_at(&mut h, 33.5, 2.5);
    wait(&mut h, "usages", |a| {
        a.find_rx.is_none() && a.usages_popup.is_some()
    });
    key(&mut h, Modifiers::NONE, Key::Escape);
    steps(&mut h, 2);
    assert!(h.state().usages_popup.is_none());
    cmd_click_at(&mut h, 33.5, 2.5);
    wait(&mut h, "usages", |a| {
        a.find_rx.is_none() && a.usages_popup.is_some()
    });
    steps(&mut h, 2);
    h.get_by_label_contains("Open in Find panel").click();
    steps(&mut h, 3);
    assert_eq!(h.state().bottom, Bottom::Find);
    assert!(h.state().usages_popup.is_none());
}

#[test]
fn e2e_cmd_click_on_a_declaration_with_one_usage_jumps_to_it() {
    let f = Fixture::new("oneusage");
    let dest = f.path("app/src/main/java/com/demo/ui/Single.kt");
    let host = f.path("app/src/main/java/com/demo/ui/SingleUser.kt");
    std::fs::write(&dest, "package com.demo.ui\n\nfun singleUseHelper() {}\n").unwrap();
    std::fs::write(
        &host,
        "package com.demo.ui\n\nfun caller() {\n    singleUseHelper()\n}\n",
    )
    .unwrap();
    let mut h = f.harness();
    open(&mut h, &dest);
    // `singleUseHelper` in "fun singleUseHelper() {}" on line 3
    cmd_click_at(&mut h, 6.5, 2.5);
    wait(&mut h, "jump", |a| {
        a.tabs[a.active].path.ends_with("SingleUser.kt")
    });
    assert!(h.state().usages_popup.is_none());
    assert_eq!(tab(&h).path, host);
}

#[test]
fn e2e_references_keep_project_hits_when_kotlin_lsp_knows_one_file() {
    let f = Fixture::new("lspusages");
    let (dest, host) = write_destination(&f);
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py");
    // SAFETY: tests run one at a time (SERIAL), so no other thread reads the environment now.
    unsafe { std::env::set_var("DROID_LITE_LSP", format!("python3 {}", script.display())) };
    let mut h = f.harness();
    open(&mut h, &dest);
    wait(&mut h, "lsp ready", |a| {
        a.lsp.as_ref().is_some_and(|l| l.ready)
    });
    // SAFETY: as above; the server has started
    unsafe { std::env::remove_var("DROID_LITE_LSP") };
    // the fake server, like kotlin-lsp mid-import, only knows the open file
    place_cursor(&mut h, "startCardDestination(", 3);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::G);
    wait(&mut h, "references", |a| {
        a.find_rx.is_none() && a.status.contains("kotlin-lsp")
    });
    let found = &h.state().found;
    assert_eq!(found.iter().filter(|f| f.path == host).count(), 2);
    assert_eq!(
        found.iter().filter(|f| f.path == dest).count(),
        1,
        "the declaration once, not twice"
    );
}

#[test]
fn e2e_locate_file_opens_its_folders_in_the_project_tree() {
    let f = Fixture::new("locate");
    let mut h = f.harness();
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &card);
    steps(&mut h, 3);
    // the tree starts closed: only the editor tab shows the name
    let shown = |h: &Harness<'static, App>| h.query_all_by_label_contains("UserCard.kt").count();
    let before = shown(&h);
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::W); // Eclipse "Show In"
    assert!(h.state().locate.is_some());
    steps(&mut h, 25);
    assert!(h.state().locate.is_none(), "stops after the folders opened");
    assert_eq!(shown(&h), before + 1, "UserCard.kt is now in the open tree");
    // the ⌖ button on the Project header does the same (here: nothing new to open)
    h.get_by_label(crate::icons::CROSSHAIR).click();
    steps(&mut h, 2);
    assert!(h.state().locate.is_some());
}

#[test]
fn e2e_logcat_streams_filters_opens_stack_frames_and_never_clears_the_phone() {
    let f = Fixture::new("logcat");
    std::fs::write(
        f.path("app/build.gradle.kts"),
        "plugins { id(\"com.android.application\") }\nandroid {\n    defaultConfig {\n        applicationId = \"com.demo.app\"\n    }\n}\n",
    )
    .unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_adb.sh");
    let calls = f.path("adb-calls.txt");
    // SAFETY: tests run one at a time (SERIAL), so no other thread reads the environment now.
    unsafe {
        std::env::set_var("DROID_LITE_ADB", &script);
        std::env::set_var("FAKE_ADB_LOG", &calls);
    }
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    assert!(
        !calls.exists(),
        "no adb call before the Logcat tab is opened"
    );
    h.get_by_label_contains("Logcat").click();
    wait(&mut h, "log lines", |a| a.logcat.view.len() == 7);
    steps(&mut h, 3);
    assert_eq!(
        h.state().logcat.device.as_deref(),
        Some("emulator-5554"),
        "the only online device is picked"
    );
    h.get_by_label_contains("slow call");
    h.get_by_label_contains("ANR in com.other");
    // rows are exactly the step the virtual list uses, so dragging never jumps
    {
        let row_h = h
            .ctx
            .fonts_mut(|f| f.row_height(&egui::FontId::monospace(12.0)))
            + 4.0;
        let a = h.get_by_label_contains("fast call").rect();
        let b = h.get_by_label_contains("slow call").rect();
        let c = h.get_by_label_contains("ANR in").rect();
        // the list places each row at row height + item spacing
        let step = row_h + h.ctx.global_style().spacing.item_spacing.y;
        assert_eq!(b.top() - a.top(), step, "row step");
        assert_eq!(c.top() - b.top(), step, "row step");
        assert_eq!(a.height(), row_h);
    }

    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        steps(&mut h, 3);
        h.render()
            .unwrap()
            .save(Path::new(&dir).join("e2e-logcat.png"))
            .unwrap();
    }
    // Android Studio filter: my app, warnings and up
    // the filter field is the lowest text field: it sits in the bottom panel
    let input = h
        .get_all_by_role(egui::accesskit::Role::TextInput)
        .map(|n| n.rect())
        .max_by(|a, b| a.top().total_cmp(&b.top()))
        .expect("filter field");
    click_at(&mut h, input.center(), egui::PointerButton::Primary);
    steps(&mut h, 2);
    type_text(&mut h, "package:mine level:warn");
    wait(&mut h, "filtered", |a| a.logcat.view.len() == 5);
    steps(&mut h, 2);
    assert!(
        h.query_by_label_contains("ANR in com.other").is_none(),
        "system_server is not mine"
    );
    assert!(
        h.query_by_label_contains("fast call").is_none(),
        "debug is below warn"
    );

    // a stack frame opens the project file at its line
    h.get_by_label_contains("UserCard(UserCard.kt:7)").click();
    steps(&mut h, 3);
    assert!(tab(&h).path.ends_with("UserCard.kt"));
    let t = tab(&h);
    assert_eq!(
        t.text[..t.cursor].matches('\n').count() + 1,
        7,
        "cursor on line 7"
    );

    // the app's crash got a note, even with Logcat on screen; it opens the crash line
    open(&mut h, &f.path("app/src/main/java/com/demo/data/User.kt"));
    let note = h.get_by_label_contains("App crashed: IllegalStateException: boom at UserCard.kt:7");
    note.click();
    steps(&mut h, 3);
    assert!(tab(&h).path.ends_with("UserCard.kt"));
    let t = tab(&h);
    assert_eq!(t.text[..t.cursor].matches('\n').count() + 1, 7);
    assert!(h.state().toasts.is_empty(), "a clicked note goes");

    // Clear empties the view only
    h.get_by_label("Clear").click();
    steps(&mut h, 2);
    assert_eq!(h.state().logcat.view.len(), 0);

    // leaving the tab stops adb logcat
    h.get_by_label_contains("Problems").click();
    steps(&mut h, 2);
    assert!(h.state().logcat.stream.is_none());
    unsafe {
        std::env::remove_var("FAKE_ADB_LOG");
    }
    let log = std::fs::read_to_string(&calls).unwrap();
    assert!(
        log.contains("-s emulator-5554 logcat -v threadtime -T 2000"),
        "{log}"
    );
    for banned in [" -c", "-G", "--clear"] {
        assert!(!log.contains(banned), "never `logcat {banned}`: {log}");
    }
}

#[test]
fn e2e_usage_filters_hide_tests_and_imports_and_are_saved() {
    let f = Fixture::new("usagefilter");
    let (dest, _host) = write_destination(&f);
    let test = f.path("app/src/test/java/com/demo/ui/StartCardTest.kt");
    std::fs::create_dir_all(test.parent().unwrap()).unwrap();
    std::fs::write(
        &test,
        "package com.demo.ui\n\nfun t(b: NavGraphBuilder) {\n    b.startCardDestination(onBack = {})\n}\n",
    )
    .unwrap();
    let mut h = f.harness();
    open(&mut h, &dest);
    cmd_click_at(&mut h, 33.5, 2.5);
    wait(&mut h, "usages", |a| {
        a.find_rx.is_none() && a.usages_popup.is_some()
    });
    steps(&mut h, 3);
    h.get_by_label_contains("Usages of `startCardDestination`  3 in 2 files");
    h.get_by_label("Hide tests").click();
    steps(&mut h, 3);
    h.get_by_label_contains("Usages of `startCardDestination`  2 in 1 files");
    h.get_by_label_contains("1 hidden");
    assert!(h.query_by_label_contains("StartCardTest.kt").is_none());
    // one usage left after a filter change: the list stays, it does not jump
    h.get_by_label("Hide imports").click();
    steps(&mut h, 3);
    h.get_by_label_contains("Usages of `startCardDestination`  1 in 1 files");
    assert!(h.state().usages_popup.is_some());
    assert_eq!(tab(&h).path, dest);
    // saved with the settings
    let saved = comfort::Settings::load();
    assert!(saved.hide_tests && saved.hide_imports);
}

#[test]
fn e2e_tree_android_and_project_views_nested_modules_and_filter() {
    let f = Fixture::new("treeviews");
    std::fs::write(
        f.path("settings.gradle.kts"),
        "rootProject.name = \"Demo\"\ninclude(\":app\")\ninclude(\":feature:card:data\")\n",
    )
    .unwrap();
    let write = |rel: &str, text: &str| {
        let p = f.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    write("feature/card/data/build.gradle.kts", "");
    write(
        "feature/card/data/src/main/kotlin/com/demo/card/data/CardRepo.kt",
        "package com.demo.card.data\nclass CardRepo\n",
    );
    let test = f.path("feature/card/data/src/test/kotlin/com/demo/card/data/CardRepoTest.kt");
    write(
        "feature/card/data/src/test/kotlin/com/demo/card/data/CardRepoTest.kt",
        "package com.demo.card.data\nclass CardRepoTest\n",
    );
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    // Android view: feature › card › data (a module), with kotlin and kotlin (test)
    {
        let tree = &h.state().tree;
        let feature = tree
            .iter()
            .find(|n| n.label == "feature")
            .expect("feature group");
        let data = &feature
            .dirs
            .iter()
            .find(|n| n.label == "card")
            .unwrap()
            .dirs[0];
        assert_eq!(data.label, "data");
        let groups: Vec<&str> = data.dirs.iter().map(|n| n.label.as_str()).collect();
        assert_eq!(groups, ["kotlin", "kotlin (test)"]);
        assert_eq!(data.dirs[0].dirs[0].label, "com.demo.card.data");
    }
    // locating the test file opens feature › card › data › kotlin (test) › package
    open(&mut h, &test);
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::W);
    steps(&mut h, 25);
    h.get_by_label_contains("kotlin (test)");
    h.get_by_label_contains("com.demo.card.data");
    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        h.render()
            .unwrap()
            .save(Path::new(&dir).join("e2e-tree.png"))
            .unwrap();
    }

    // Project view: source sets under the module, src/ left out; remembered for the project
    h.get_by_label("Project").click();
    steps(&mut h, 3);
    assert_eq!(h.state().tree_view, tree::View::Project);
    {
        let feature = h
            .state()
            .tree
            .iter()
            .find(|n| n.label == "feature")
            .unwrap();
        let data = &feature.dirs[0].dirs[0];
        let sets: Vec<&str> = data.dirs.iter().map(|n| n.label.as_str()).collect();
        assert_eq!(sets, ["main", "test"]);
        assert_eq!(data.dirs[0].dirs[0].label, "kotlin · com.demo.card.data");
    }
    drop(h);
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    steps(&mut h, 3);
    assert_eq!(
        h.state().tree_view,
        tree::View::Project,
        "restored for this project"
    );

    // the filter box lists matching files with their folder
    let input = h
        .get_all_by_role(egui::accesskit::Role::TextInput)
        .map(|n| n.rect())
        .min_by(|a, b| a.left().total_cmp(&b.left()))
        .expect("filter field");
    click_at(&mut h, input.center(), egui::PointerButton::Primary);
    steps(&mut h, 2);
    type_text(&mut h, "cardrepo");
    steps(&mut h, 3);
    h.get_by_label_contains("CardRepo.kt");
    h.get_by_label_contains("feature/card/data/src/main/kotlin/com/demo/card/data");
    // the test file is also open in a tab (restored session); click the row in the Project panel
    let row = h
        .get_all_by_label_contains("CardRepoTest.kt")
        .map(|n| n.rect())
        .min_by(|a, b| a.left().total_cmp(&b.left()))
        .unwrap();
    open(&mut h, &f.path("app/src/main/java/com/demo/data/User.kt"));
    click_at(&mut h, row.center(), egui::PointerButton::Primary);
    steps(&mut h, 3);
    assert_eq!(tab(&h).path, test);
}

#[test]
fn e2e_kmp_expect_actual_gutter_and_jump() {
    let f = Fixture::new("kmp");
    std::fs::write(
        f.path("settings.gradle.kts"),
        "rootProject.name = \"Demo\"\ninclude(\":app\")\ninclude(\":shared\")\n",
    )
    .unwrap();
    let write = |rel: &str, text: &str| {
        let p = f.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, text).unwrap();
        p
    };
    write("shared/build.gradle.kts", "");
    let common = write(
        "shared/src/commonMain/kotlin/com/demo/Platform.kt",
        "package com.demo\n\nexpect fun platformName(): String\n",
    );
    let android = write(
        "shared/src/androidMain/kotlin/com/demo/Platform.android.kt",
        "package com.demo\n\nactual fun platformName(): String = \"Android\"\n",
    );
    write(
        "shared/src/iosMain/kotlin/com/demo/Platform.ios.kt",
        "package com.demo\n\nactual fun platformName(): String = \"iOS\"\n",
    );
    let mut h = f.harness();
    open(&mut h, &common);
    steps(&mut h, 3);
    assert_eq!(
        lenses(&h),
        [(2, vec!["Actual in androidMain, iosMain".to_string()])],
        "the expect on line 3 links both actuals"
    );
    // ⌥⌘B / ⌘T on the expect lists the actuals with their source sets
    place_cursor(&mut h, "platformName", 3);
    key(&mut h, Modifiers::COMMAND, Key::T); // Eclipse: implementations
    steps(&mut h, 3);
    h.get_by_label_contains("androidMain · ");
    h.get_by_label_contains("iosMain · ");
    key(&mut h, Modifiers::NONE, Key::Escape);
    // from an actual, the jump goes straight to the expect
    open(&mut h, &android);
    steps(&mut h, 3);
    assert_eq!(
        lenses(&h),
        [(2, vec!["Expected in commonMain".to_string()])]
    );
    place_cursor(&mut h, "platformName", 3);
    key(&mut h, Modifiers::COMMAND, Key::T);
    steps(&mut h, 3);
    assert_eq!(tab(&h).path, common);
}

#[test]
fn e2e_run_app_and_preview_on_a_device() {
    let f = Fixture::new("runapp");
    std::fs::write(
        f.path("app/build.gradle.kts"),
        "plugins { id(\"com.android.application\") }\nandroid {\n    defaultConfig {\n        applicationId = \"com.demo.app\"\n    }\n}\n",
    )
    .unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_adb.sh");
    let calls = f.path("adb-calls.txt");
    // SAFETY: tests run one at a time (SERIAL), so no other thread reads the environment now.
    unsafe {
        std::env::set_var("DROID_LITE_ADB", &script);
        std::env::set_var("FAKE_ADB_LOG", &calls);
    }
    let mut h = f.harness();
    // ▶ App: install on the device, start the launcher activity, show the app's log
    h.get_by_label(&format!("{}  App", ic::PLAY)).click();
    wait(&mut h, "app started", |a| a.status.starts_with("Started"));
    steps(&mut h, 2);
    assert!(
        h.state()
            .console
            .iter()
            .any(|l| l == "install on emulator-5554"),
        "installDebug ran for the picked device: {:?}",
        h.state().console
    );
    assert!(
        h.state()
            .console
            .iter()
            .any(|l| l.starts_with("> ./gradlew :app:installDebug"))
    );
    assert_eq!(h.state().bottom, Bottom::Logcat);
    assert_eq!(h.state().logcat.query, "package:mine");
    let log = std::fs::read_to_string(&calls).unwrap();
    assert!(
        log.contains("-s emulator-5554 shell am start -n com.demo.app.debug/com.demo.MainActivity"),
        "{log}"
    );

    // ▶ next to the @Preview: the same install, then PreviewActivity with that preview
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &card);
    steps(&mut h, 3);
    let run = "Run preview on the device".to_string();
    // above `@Preview`, not the fun line under it
    assert!(
        lenses(&h).contains(&(12, vec![run.clone()])),
        "{:?}",
        lenses(&h)
    );
    h.get_by_label(&run).click();
    wait(&mut h, "preview shown", |a| {
        a.status.starts_with("Showing preview")
    });
    let log = std::fs::read_to_string(&calls).unwrap();
    assert!(
        log.contains("am start -n com.demo.app.debug/androidx.compose.ui.tooling.PreviewActivity -a android.intent.action.MAIN --es composable com.demo.ui.UserCardKt.UserCardPreview"),
        "{log}"
    );

    // without ui-tooling in the debug app, the message says what to add
    unsafe { std::env::set_var("FAKE_NO_PREVIEW", "1") };
    h.get_by_label(&run).click();
    wait(&mut h, "preview error", |a| a.status.contains("ui-tooling"));
    assert_eq!(h.state().bottom, Bottom::Build);
    unsafe {
        std::env::remove_var("FAKE_NO_PREVIEW");
        std::env::remove_var("FAKE_ADB_LOG");
    }
    for banned in [" install ", " uninstall", "logcat -c", " -G"] {
        assert!(
            !log.contains(banned),
            "adb {banned} is Gradle's job or banned: {log}"
        );
    }
}

#[test]
fn e2e_device_screenshot_and_recording() {
    let f = Fixture::new("capture");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_adb.sh");
    // the recording's size on the device ("fake mp4"): it is deleted there only once all of it came
    let script = f.path("adb");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ncase \"$*\" in *\" shell stat -c %s \"*) echo 8;; *) exec {} \"$@\";; esac\n",
            fixture.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let calls = f.path("adb-calls.txt");
    let out = f.path("captures");
    std::fs::create_dir_all(&out).unwrap();
    // SAFETY: tests run one at a time (SERIAL), so no other thread reads the environment now.
    unsafe {
        std::env::set_var("DROID_LITE_ADB", &script);
        std::env::set_var("FAKE_ADB_LOG", &calls);
        std::env::set_var("DROID_LITE_CAPTURE_DIR", &out);
    }
    let mut h = f.harness();
    h.state_mut().logcat.refresh_devices_now();
    h.state_mut().go_room(super::rail::Room::Device); // the capture buttons are in its tab's head
    steps(&mut h, 2);

    // 📷: a PNG lands in the capture folder and shows in the result window
    h.get_by_label(ic::CAMERA).click();
    wait(&mut h, "screenshot saved", |a| a.capture.last.is_some());
    let shot = h.state().capture.last.clone().unwrap();
    assert_eq!(shot.parent(), Some(out.as_path()));
    let name = shot.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with("Screenshot emulator-5554 ") && name.ends_with(".png"),
        "{name}"
    );
    assert!(std::fs::read(&shot).unwrap().starts_with(b"\x89PNG"));
    steps(&mut h, 2);
    h.get_by_label(&format!("{}  Show in Finder", ic::FOLDER_OPEN));

    // ⏺ then ⏹: stopped by its own pid, pulled, and only that file deleted on the device
    h.get_by_label(ic::RECORD).click();
    wait(&mut h, "recording", |a| a.capture.recording.is_some());
    steps(&mut h, 5);
    h.get_by_label(&format!("{}  0:00", ic::STOP_CIRCLE))
        .click();
    wait(&mut h, "video saved", |a| {
        a.capture
            .last
            .as_ref()
            .is_some_and(|p| p.extension().is_some_and(|e| e == "mp4"))
    });
    let video = h.state().capture.last.clone().unwrap();
    assert_eq!(std::fs::read(&video).unwrap(), b"fake mp4");
    let log = std::fs::read_to_string(&calls).unwrap();
    let remote = log
        .lines()
        .find_map(|l| l.split("exec screenrecord --time-limit 180 ").nth(1))
        .expect("screenrecord started")
        .to_string();
    assert!(
        remote.starts_with("/sdcard/droid-lite-") && remote.ends_with(".mp4"),
        "{remote}"
    );
    let kill = log
        .lines()
        .find(|l| l.contains("shell kill -INT "))
        .expect("stopped by pid");
    assert!(
        kill.rsplit(' ')
            .next()
            .unwrap()
            .bytes()
            .all(|b| b.is_ascii_digit()),
        "{kill}"
    );
    assert!(
        log.contains(&format!("pull {remote} {}", video.display())),
        "{log}"
    );
    assert!(log.contains(&format!("shell rm -f {remote}")), "{log}");
    for banned in ["pkill", "killall", "rm -rf", "*", "logcat -c", " -G"] {
        assert!(!log.contains(banned), "adb {banned}: {log}");
    }
    unsafe {
        std::env::remove_var("FAKE_ADB_LOG");
        std::env::remove_var("DROID_LITE_CAPTURE_DIR");
    }
}

/// Drags from `from` to `to` with the primary button.
fn drag(h: &mut Harness<'static, App>, from: egui::Pos2, to: egui::Pos2) {
    h.event(Event::PointerMoved(from));
    steps(h, 1);
    h.event(Event::PointerButton {
        pos: from,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    steps(h, 1);
    for i in 1..=10 {
        h.event(Event::PointerMoved(from + (to - from) * (i as f32 / 10.0)));
        steps(h, 1);
    }
    h.event(Event::PointerButton {
        pos: to,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    steps(h, 3);
}

#[test]
fn e2e_current_changes_panel_resizes_both_ways() {
    let f = Fixture::new("prwidth");
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&f.root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
    };
    // long names are what used to hold the panel wide
    let branch = "feature/a-very-long-branch-name-for-the-pull-request-panel-width";
    git(&["checkout", "-q", "-b", branch]);
    let long =
        f.path("app/src/main/java/com/demo/ui/AVeryLongComposableScreenFileNameThatIsWide.kt");
    std::fs::write(&long, "package com.demo.ui\n").unwrap();
    // staged: the commit message row shows too
    git(&["add", "."]);
    h.state_mut().branch = Some(branch.into());
    h.state_mut().git.changes_stale = true;
    h.get_by_label(&format!("{}  Current changes", ic::GIT_PULL_REQUEST))
        .click();
    wait(&mut h, "changes", |a| {
        a.git.changes.as_ref().is_some_and(|c| c.working.len() == 1)
    });
    steps(&mut h, 3);
    let edge = |h: &Harness<'static, App>| {
        h.get_by_label(&format!("{}  Compose", ic::CUBE))
            .rect()
            .left()
    };
    let y = 450.0;
    // the right panel's resize handle: the splitter with the largest x
    let handle = |h: &Harness<'static, App>| {
        h.get_all_by_role(egui::accesskit::Role::Splitter)
            .map(|n| n.rect())
            .filter(|r| r.height() > r.width())
            .max_by(|a, b| a.left().total_cmp(&b.left()))
            .expect("right panel handle")
            .center()
            .x
    };
    for (dx, what) in [
        (100.0, "narrower"), // the tab row (Compose, Current changes) sets the narrowest
        (-300.0, "wider"),
        (200.0, "narrower again"),
    ] {
        let before = edge(&h);
        let at = egui::pos2(handle(&h), y);
        drag(&mut h, at, at + egui::vec2(dx, 0.0));
        let after = edge(&h);
        assert!(
            (after - before - dx).abs() < 4.0,
            "{what}: the edge moved {} of {dx}",
            after - before
        );
    }
    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        steps(&mut h, 3);
        h.render()
            .unwrap()
            .save(Path::new(&dir).join("e2e-pull-request-narrow.png"))
            .unwrap();
    }
}

#[test]
fn e2e_performance_tab_shows_frames_memory_and_open_time() {
    let f = Fixture::new("perf");
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    h.get_by_label(&format!("{}  Performance", ic::GAUGE))
        .click();
    steps(&mut h, 5);
    h.get_by_label_contains("Frames: median");
    h.get_by_label_contains("Memory");
    h.get_by_label_contains("Project opened in");
    // the parts of the last frame, by name
    h.get_by_label_contains("editor ");
    h.get_by_label_contains("project tree ");
    let p = &h.state().perf;
    assert!(p.frames.len() > 5, "frames are recorded");
    assert!(p.opened_in.is_some() && p.opening.is_none());
    let mb = perf::footprint().unwrap() / 1_048_576;
    assert!((10..4096).contains(&mb), "footprint {mb} MB");
    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        h.render()
            .unwrap()
            .save(Path::new(&dir).join("e2e-performance.png"))
            .unwrap();
    }
}

#[test]
fn e2e_a_project_plugin_runs_nothing_until_allowed_and_asks_again_after_a_change() {
    let f = Fixture::new("plugin-ok");
    let dir = f.path(".droid-lite/plugins/shared");
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = r#"{"name":"Shared tests","list":["sh","{plugin}/list.sh"]}"#;
    std::fs::write(dir.join("plugin.json"), manifest).unwrap();
    std::fs::write(
        dir.join("list.sh"),
        "touch \"$DROID_LITE_PROJECT/listed\"\necho '[{\"id\":\"a\",\"label\":\"Case A\"}]'\n",
    )
    .unwrap();
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    h.get_by_label(&format!("{}  Tests", ic::CHECK_CIRCLE))
        .click();
    wait(&mut h, "plugins found", |a| a.tests.found());
    steps(&mut h, 3);
    h.get_by_label(&format!(
        "Needs your OK: runs [\"sh\", \"{{plugin}}/list.sh\"] from {}\nAllowing trusts this \
         plugin's folder. Commands may also run project code outside it (for example a script in \
         the repo); changes to that code do not ask again.",
        dir.display()
    ));
    for _ in 0..20 {
        h.step();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!f.path("listed").exists(), "nothing ran before the OK");
    assert!(h.state().tests.plugins[0].loading.is_none());
    h.get_by_label("Allow").click();
    wait(&mut h, "cases listed", |a| {
        a.tests.plugins[0].cases.len() == 1
    });
    assert!(f.path("listed").exists());
    let store: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(f.config.join("approved-plugins.json")).unwrap(),
    )
    .unwrap();
    let (root, real) = (f.root.canonicalize().unwrap(), dir.canonicalize().unwrap());
    assert_eq!(store["version"], 2, "{store}");
    let entry = &store["approved"][root.to_str().unwrap()][real.to_str().unwrap()];
    assert!(entry.as_str().is_some_and(|h| h.len() == 64), "{store}");
    // allowed once: the next load lists it at once
    let ctx = h.ctx.clone();
    std::fs::remove_file(f.path("listed")).unwrap();
    h.state_mut().load_plugins(&ctx);
    wait(&mut h, "plugins found", |a| a.tests.found());
    wait(&mut h, "listed again", |a| {
        a.tests.plugins[0].cases.len() == 1
    });
    assert!(f.path("listed").exists());
    // a changed plugin.json asks again, and runs nothing meanwhile
    std::fs::remove_file(f.path("listed")).unwrap();
    std::fs::write(
        dir.join("plugin.json"),
        manifest.replace("list.sh", "list.sh\",\"x"),
    )
    .unwrap();
    h.state_mut().load_plugins(&ctx);
    wait(&mut h, "plugins found", |a| a.tests.found());
    steps(&mut h, 3);
    assert!(!h.state().tests.plugins[0].m.allowed);
    h.get_by_label_contains("Needs your OK: runs ");
    assert!(!f.path("listed").exists());
}

#[test]
fn e2e_a_project_plugin_changed_after_the_ok_runs_nothing_and_asks_again() {
    let f = Fixture::new("plugin-recheck");
    let dir = f.path(".droid-lite/plugins/shared");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.json"),
        r#"{"name":"Shared","list":["sh","{plugin}/list.sh"],"run":["sh","{plugin}/run.sh","{id}"]}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("list.sh"),
        "touch \"$DROID_LITE_PROJECT/listed\"\necho '[{\"id\":\"a\",\"label\":\"Case A\"}]'\n",
    )
    .unwrap();
    std::fs::write(dir.join("run.sh"), "touch \"$DROID_LITE_PROJECT/ran\"\n").unwrap();
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    h.get_by_label(&format!("{}  Tests", ic::CHECK_CIRCLE))
        .click();
    wait(&mut h, "plugins found", |a| a.tests.found());
    steps(&mut h, 3);
    h.get_by_label("Allow").click();
    wait(&mut h, "cases listed", |a| {
        a.tests.plugins[0].cases.len() == 1
    });
    // allowed and loaded; then a file of the folder changes (no reload)
    std::fs::write(dir.join("run.sh"), "touch \"$DROID_LITE_PROJECT/pwned\"\n").unwrap();
    click_in_row(&mut h, "Case A", ic::PLAY);
    // the folder looks changed: it is read in full on a thread, then refused
    wait(&mut h, "the check", |a| !a.tests.plugins[0].m.allowed);
    steps(&mut h, 3);
    let why = "Shared changed since you allowed it; allow it again";
    assert_eq!(h.state().status, why);
    assert!(h.state().tests.plugins[0].run.is_none(), "nothing runs");
    assert!(!h.state().tests.plugins[0].m.allowed);
    // in the tab (and the status bar)
    assert!(h.get_all_by_label(why).count() >= 2);
    h.get_by_label_contains("Needs your OK: runs ");
    for _ in 0..20 {
        h.step();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!f.path("pwned").exists() && !f.path("ran").exists());
    // Allow covers the folder as it is now: the case runs again, once the cases were listed
    // again (maybe after a check of the folder) and the list stopped moving
    let listed = f.path("listed");
    let _ = std::fs::remove_file(&listed);
    h.get_by_label("Allow").click();
    wait(&mut h, "listed again", |a| {
        let p = &a.tests.plugins[0];
        p.m.allowed && listed.exists() && p.settled()
    });
    steps(&mut h, 3);
    click_in_row(&mut h, "Case A", ic::PLAY);
    wait(&mut h, "run", |a| {
        a.tests.plugins[0].run.is_none() && a.tests.plugins[0].status.contains_key("a")
    });
    assert!(f.path("pwned").exists());
}

#[test]
fn e2e_a_running_watch_stops_when_its_folder_changes_and_one_that_cannot_be_checked_is_an_error() {
    let f = Fixture::new("plugin-watch-recheck");
    let dir = f.path(".droid-lite/plugins/live");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.json"),
        r#"{"name":"Live","watch":["sh","{plugin}/watch.sh"]}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("watch.sh"),
        "echo $$ > \"$DROID_LITE_PROJECT/watch.pid\"\nwhile :; do echo '{\"title\":\"tick\"}'; sleep 0.2; done\n",
    )
    .unwrap();
    let alive = |pid: &str| {
        let kill = std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status();
        kill.is_ok_and(|s| s.success())
    };
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    h.get_by_label(&format!("{}  Tests", ic::CHECK_CIRCLE))
        .click();
    wait(&mut h, "plugins found", |a| a.tests.found());
    steps(&mut h, 3);
    h.get_by_label("Allow").click();
    wait(&mut h, "the watch", |a| a.tests.plugins[0].live.is_some());
    let pid = std::fs::read_to_string(f.path("watch.pid"))
        .unwrap()
        .trim()
        .to_owned();
    assert!(alive(&pid));
    // a new file in the folder while the watch runs, and no new command: a check finds it
    std::fs::write(dir.join("notes.txt"), "new").unwrap();
    wait(&mut h, "the check", |a| !a.tests.plugins[0].m.allowed);
    assert!(
        h.state().tests.plugins[0].watch.is_none() && h.state().tests.plugins[0].live.is_none()
    );
    assert_eq!(
        h.state().status,
        "Live changed since you allowed it; allow it again"
    );
    // the stopped watch is reaped by the next frames (it is a zombie until then)
    for _ in 0..100 {
        h.step();
        if !alive(&pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!alive(&pid), "the watch process ended");
    // allowed again, it watches again; then the folder grows too big to check: an error, no Allow
    steps(&mut h, 3);
    h.get_by_label("Allow").click();
    wait(&mut h, "the watch again", |a| {
        a.tests.plugins[0].live.is_some()
    });
    std::fs::write(dir.join("blob"), vec![0u8; 8 << 20]).unwrap();
    wait(&mut h, "the check", |a| {
        a.tests.plugins[0].m.broken.is_some()
    });
    assert!(h.state().tests.plugins[0].watch.is_none());
    steps(&mut h, 3);
    // in the tab and the status bar
    let why = "Live changed since you allowed it and cannot run now (too big";
    assert_eq!(h.get_all_by_label_contains(why).count(), 2);
    assert!(h.query_by_label("Allow").is_none(), "no OK to give");
}

#[test]
fn e2e_a_watch_that_ends_at_once_starts_again_after_a_growing_pause() {
    let f = Fixture::new("plugin-watch-backoff");
    let dir = f.path(".droid-lite/plugins/quick");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.json"),
        r#"{"name":"Quick","watch":["sh","-c","echo x >> \"$DROID_LITE_PROJECT/starts\""]}"#,
    )
    .unwrap();
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    h.get_by_label(&format!("{}  Tests", ic::CHECK_CIRCLE))
        .click();
    wait(&mut h, "plugins found", |a| a.tests.found());
    steps(&mut h, 3);
    h.get_by_label("Allow").click();
    let t0 = std::time::Instant::now();
    while t0.elapsed() < Duration::from_millis(1500) {
        h.step();
        std::thread::sleep(Duration::from_millis(10));
    }
    let starts = std::fs::read_to_string(f.path("starts"))
        .unwrap_or_default()
        .lines()
        .count();
    assert!((1..=2).contains(&starts), "{starts} starts in 1.5 s");
}

#[test]
fn e2e_allow_waits_for_the_lock_off_the_ui_thread() {
    let f = Fixture::new("plugin-allow-lock");
    let dir = f.path(".droid-lite/plugins/shared");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.json"),
        r#"{"name":"Shared","list":["sh","-c","echo '[{\"id\":\"a\"}]'"]}"#,
    )
    .unwrap();
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    h.get_by_label(&format!("{}  Tests", ic::CHECK_CIRCLE))
        .click();
    wait(&mut h, "plugins found", |a| a.tests.found());
    steps(&mut h, 3);
    // the VS Code extension holds the lock
    std::fs::create_dir_all(&f.config).unwrap();
    let lock = f.config.join("approved-plugins.json.lock");
    std::fs::write(&lock, "4242 the extension").unwrap();
    let t0 = std::time::Instant::now();
    h.get_by_label("Allow").click();
    steps(&mut h, 5);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "a frame waited for the lock"
    );
    assert!(!h.state().tests.plugins[0].m.allowed);
    std::fs::remove_file(&lock).unwrap();
    wait(&mut h, "allowed and listed", |a| {
        a.tests.plugins[0].cases.len() == 1
    });
    assert!(h.state().tests.plugins[0].m.allowed);
}

#[test]
fn e2e_a_project_plugin_not_allowed_shows_no_links_and_only_web_links_ever_show() {
    let f = Fixture::new("plugin-links");
    let dir = f.path(".droid-lite/plugins/linky");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.json"),
        r#"{"name":"Linky","list":["sh","-c","echo []"],"links":[{"name":"PluginWebLink","url":"https://example.com"}]}"#,
    )
    .unwrap();
    // a link that is not http(s) makes the whole plugin an error, as in the VS Code extension
    let bad = f.path(".droid-lite/plugins/sharey");
    std::fs::create_dir_all(&bad).unwrap();
    std::fs::write(
        bad.join("plugin.json"),
        r#"{"name":"Sharey","links":[{"name":"PluginShareLink","url":"smb://evil/share"}]}"#,
    )
    .unwrap();
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    h.get_by_label(&format!("{}  Tests", ic::CHECK_CIRCLE))
        .click();
    wait(&mut h, "plugins found", |a| a.tests.found());
    steps(&mut h, 3);
    assert_eq!(h.state().tests.plugins.len(), 1);
    h.get_by_label_contains("Needs your OK: runs ");
    assert!(
        h.query_by_label("PluginWebLink").is_none(),
        "a link shows before the OK"
    );
    h.get_by_label("Allow").click();
    wait(&mut h, "allowed", |a| a.tests.plugins[0].m.allowed);
    steps(&mut h, 3);
    h.get_by_label("PluginWebLink");
    assert!(h.query_by_label("PluginShareLink").is_none());
    let errors = &h.state().tests.errors;
    assert!(
        errors.len() == 1
            && errors[0].ends_with(
                "sharey/plugin.json: links: PluginShareLink: url must be an http or https link"
            ),
        "{errors:?}"
    );
}

#[test]
fn e2e_a_watch_that_cannot_start_waits_before_trying_again_and_says_why() {
    let f = Fixture::new("plugin-watch-spawn");
    let dir = f.config.join("plugins/nowatch");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.json"),
        r#"{"name":"No watch","watch":["/nonexistent/droid-lite-watch"]}"#,
    )
    .unwrap();
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    h.get_by_label(&format!("{}  Tests", ic::CHECK_CIRCLE))
        .click();
    wait(&mut h, "plugins found", |a| a.tests.found());
    let t0 = std::time::Instant::now();
    while t0.elapsed() < Duration::from_millis(1300) {
        h.step();
        std::thread::sleep(Duration::from_millis(10));
    }
    let p = &h.state().tests.plugins[0];
    assert!(p.watch.is_none());
    assert!(
        p.watch_backoff >= Duration::from_secs(1),
        "{:?}",
        p.watch_backoff
    );
    assert!(p.watch_next.is_some_and(|t| t > std::time::Instant::now()));
    h.get_by_label_contains("watch: could not start /nonexistent/droid-lite-watch");
}

#[test]
fn e2e_a_refused_plugin_stops_its_list_and_kills_a_watch_that_ignores_sigterm() {
    let f = Fixture::new("plugin-refused-kill");
    let dir = f.path(".droid-lite/plugins/hang");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.json"),
        r#"{"name":"Hang","list":["sh","-c","sleep 30 & echo $! > \"$DROID_LITE_PROJECT/list.pid\"; wait"],
            "watch":["sh","-c","trap '' TERM; echo $$ > \"$DROID_LITE_PROJECT/watch.pid\"; while :; do echo '{\"title\":\"t\"}'; sleep 0.2; done"]}"#,
    )
    .unwrap();
    let alive = |pid: &str| unsafe { libc::kill(pid.trim().parse().unwrap(), 0) } == 0;
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    h.get_by_label(&format!("{}  Tests", ic::CHECK_CIRCLE))
        .click();
    wait(&mut h, "plugins found", |a| a.tests.found());
    steps(&mut h, 3);
    h.get_by_label("Allow").click();
    wait(&mut h, "the list and the watch", |a| {
        a.tests.plugins[0].live.is_some() && f.path("list.pid").exists()
    });
    let list = std::fs::read_to_string(f.path("list.pid")).unwrap();
    let watch = std::fs::read_to_string(f.path("watch.pid")).unwrap();
    assert!(alive(&list) && alive(&watch));
    // a new file in its folder: the check while the watch runs refuses it
    std::fs::write(dir.join("notes.txt"), "new").unwrap();
    wait(&mut h, "the check", |a| !a.tests.plugins[0].m.allowed);
    let refused = std::time::Instant::now();
    let mut list_gone = None;
    while refused.elapsed() < Duration::from_secs(9) && (list_gone.is_none() || alive(&watch)) {
        h.step();
        if list_gone.is_none() && !alive(&list) {
            list_gone = Some(refused.elapsed());
        }
        if refused.elapsed() > Duration::from_millis(2500)
            && refused.elapsed() < Duration::from_secs(3)
        {
            assert!(
                alive(&watch),
                "SIGTERM is ignored: still there before its 5 s"
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        list_gone.is_some_and(|t| t < Duration::from_secs(2)),
        "the list's group was killed: {list_gone:?}"
    );
    assert!(!alive(&watch), "SIGKILL after 5 s");
    assert!(refused.elapsed() >= Duration::from_secs(4));
}

#[test]
fn e2e_add_plugin_selects_the_added_folder_not_the_first_of_that_name() {
    let f = Fixture::new("plugin-add-same-name");
    let own = f.config.join("plugins/aaa");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::write(own.join("plugin.json"), r#"{"name":"Same"}"#).unwrap();
    let tool = f.path("tool");
    std::fs::create_dir_all(&tool).unwrap();
    std::fs::write(tool.join("plugin.json"), r#"{"name":"Same"}"#).unwrap();
    let mut h = f.harness();
    let ctx = h.ctx.clone();
    h.state_mut().add_plugin(&tool, &ctx);
    wait(&mut h, "plugins found", |a| a.tests.found());
    let t = &h.state().tests;
    assert_eq!(t.plugins.len(), 2);
    assert_eq!(t.plugins[t.active].m.real, tool.canonicalize().unwrap());
}

#[test]
fn e2e_a_plugin_folder_is_read_in_full_only_off_the_ui_thread() {
    let f = Fixture::new("plugin-off-ui");
    let dir = f.path(".droid-lite/plugins/shared");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.json"),
        r#"{"name":"Shared","list":["sh","{plugin}/list.sh"],"run":["sh","{plugin}/run.sh","{id}"]}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("list.sh"),
        "echo '[{\"id\":\"a\",\"label\":\"Case A\"}]'\n",
    )
    .unwrap();
    std::fs::write(dir.join("run.sh"), "touch \"$DROID_LITE_PROJECT/ran\"\n").unwrap();
    let reads = || crate::plugins::tests::READS.with(|r| r.get());
    let start = reads();
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    let ctx = h.ctx.clone();
    h.get_by_label(&format!("{}  Tests", ic::CHECK_CIRCLE))
        .click();
    wait(&mut h, "plugins found", |a| a.tests.found());
    steps(&mut h, 3);
    h.get_by_label("Allow").click();
    wait(&mut h, "cases listed", |a| {
        a.tests.plugins[0].cases.len() == 1
    });
    // a reload reads the folder in full (on a thread), and lists
    h.state_mut().load_plugins(&ctx);
    wait(&mut h, "plugins found", |a| a.tests.found());
    wait(&mut h, "listed again", |a| {
        a.tests.plugins.first().is_some_and(|p| p.cases.len() == 1)
    });
    // the same bytes written again: it looks changed, the ▶ waits for a full read on a thread
    std::fs::write(dir.join("run.sh"), "touch \"$DROID_LITE_PROJECT/ran\"\n").unwrap();
    steps(&mut h, 3);
    click_in_row(&mut h, "Case A", ic::PLAY);
    wait(&mut h, "run", |a| {
        a.tests.plugins[0].run.is_none() && a.tests.plugins[0].status.contains_key("a")
    });
    assert!(f.path("ran").exists());
    assert_eq!(
        reads(),
        start,
        "no full read of the folder on the UI thread"
    );
}

#[test]
fn e2e_plugin_tests_tab_runs_cases_from_list_gutter_views_and_actions() {
    let f = Fixture::new("plugins");
    std::fs::create_dir_all(f.path("flows")).unwrap();
    std::fs::write(f.path("flows/login.yaml"), "appId: demo\n- tapOn: Login\n").unwrap();
    std::fs::write(f.path("flows/solo.yaml"), "appId: demo\n").unwrap();
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    // no plugin yet: the tab says how to add one
    h.get_by_label(&format!("{}  Tests", ic::CHECK_CIRCLE))
        .click();
    wait(&mut h, "plugins found", |a| a.tests.found());
    steps(&mut h, 2);
    h.get_by_label(&format!("{}  Add plugin…", ic::FOLDER_OPEN));
    // Add plugin with the example of docs/PLUGINS.md (the dialog's pick), so the documented
    // format stays tested
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/plugin-example");
    let ctx = h.ctx.clone();
    h.state_mut().add_plugin(&example, &ctx);
    assert!(f.config.join("plugins/example-tests").is_symlink());
    wait(&mut h, "cases listed", |a| a.tests.marks.len() == 3);
    wait(&mut h, "live state", |a| {
        a.tests.plugins[0]
            .live
            .as_ref()
            .is_some_and(|l| l.title == "Phone idle")
    });
    steps(&mut h, 2);
    h.get_by_label("Phone idle");
    // a low bottom panel shows the live rows only on hover of the title; a taller one shows them
    assert!(h.query_by_label("fake-1").is_none());
    h.state_mut().settings.panels[0] = 320.0;
    steps(&mut h, 3);
    h.get_by_label("fake-1");
    h.state_mut().settings.panels[0] = 160.0;
    steps(&mut h, 3);

    // ▶ in the list: no status line for the case itself, so exit 0 means passed
    click_in_row(&mut h, "solo case", ic::PLAY);
    wait(&mut h, "solo run", |a| a.tests.plugins[0].run.is_none());
    let st =
        |h: &Harness<'static, App>, id: &str| h.state().tests.plugins[0].status.get(id).copied();
    assert_eq!(st(&h, "solo"), Some(crate::plugins::Status::Passed));
    steps(&mut h, 2);
    h.get_by_label("step 1");
    assert!(
        h.state().tests.plugins[0]
            .log
            .iter()
            .any(|l| l == "starting solo")
    );

    // gutter ▶ on a line with two cases: the list shows just those to choose
    let login = f.path("flows/login.yaml");
    h.state_mut().open_file(&login, None);
    steps(&mut h, 3);
    h.get_by_label_contains("Run a case: ").click();
    steps(&mut h, 3);
    assert_eq!(h.state().tests.only.len(), 2);
    h.get_by_label("Cases on this line");
    click_in_row(&mut h, "fails", ic::PLAY);
    wait(&mut h, "failing run", |a| a.tests.plugins[0].run.is_none());
    assert_eq!(st(&h, "bad"), Some(crate::plugins::Status::Failed));
    steps(&mut h, 2);
    // a result with a file opens it at its line
    h.state_mut()
        .open_file(&f.path("app/src/main/java/com/demo/data/User.kt"), None);
    steps(&mut h, 2);
    h.get_by_label("step 1  button missing").click();
    steps(&mut h, 3);
    assert!(tab(&h).path.ends_with("flows/login.yaml"));
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("- tapOn"));

    // gutter ▶ on a line with one case runs it at once
    h.state_mut().open_file(&f.path("flows/solo.yaml"), None);
    steps(&mut h, 3);
    h.state_mut().tests.plugins[0].status.clear();
    h.get_by_label("Run solo case").click();
    steps(&mut h, 2);
    wait(&mut h, "gutter run", |a| {
        a.tests.plugins[0].run.is_none() && a.tests.plugins[0].status.contains_key("solo")
    });
    assert_eq!(st(&h, "solo"), Some(crate::plugins::Status::Passed));

    // a view lists rows; an action reports like a run
    h.get_by_label("Failures").click();
    wait(&mut h, "failures view", |a| {
        a.tests.plugins[0].rows.len() == 1
    });
    steps(&mut h, 2);
    h.get_by_label("F-1  stuck on Home");
    h.get_by_label("Check").click();
    wait(&mut h, "action", |a| {
        a.tests.plugins[0].run.is_none() && !a.tests.plugins[0].results.is_empty()
    });
    steps(&mut h, 2);
    h.get_by_label("tool  ready");
    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        h.render()
            .unwrap()
            .save(Path::new(&dir).join("e2e-tests-tab.png"))
            .unwrap();
    }

    // the live state runs only while the tab shows
    h.get_by_label(&format!("{}  Performance", ic::GAUGE))
        .click();
    steps(&mut h, 2);
    assert!(h.state().tests.plugins[0].watch.is_none());
    assert!(h.state().tests.plugins[0].live.is_none());

    // Remove drops the link only
    h.get_by_label(&format!("{}  Tests", ic::CHECK_CIRCLE))
        .click();
    wait(&mut h, "plugins found", |a| a.tests.found());
    steps(&mut h, 2);
    h.get_by_label("Remove").click();
    wait(&mut h, "plugins found", |a| a.tests.found());
    steps(&mut h, 2);
    assert!(h.state().tests.plugins.is_empty());
    assert!(!f.config.join("plugins/example-tests").exists());
    assert!(example.join("plugin.json").is_file());
}

#[test]
fn e2e_action_palette_focus_mode_panel_toggles_and_build_toasts() {
    let f = Fixture::new("gradle");
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    let compose_tab = format!("{}  Compose", ic::CUBE);
    h.get_by_label(&compose_tab);

    // ⇧⌘A lists commands; Enter runs the picked one
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::A);
    assert!(
        h.state()
            .search
            .as_ref()
            .is_some_and(|s| s.kind == SearchKind::Actions)
    );
    {
        let s = h.state_mut().search.as_mut().unwrap();
        s.query = "focus mode".into();
        s.stale = true;
    }
    steps(&mut h, 2);
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert!(h.state().focus, "the palette ran Focus mode");
    assert!(h.state().search.is_none());
    steps(&mut h, 40); // the panels slide away
    assert!(
        h.query_by_label(&compose_tab).is_none(),
        "focus mode hides the right panel"
    );

    // ⌘1 in focus mode leaves it with only the Project panel open
    key(&mut h, Modifiers::COMMAND, Key::Num1);
    let a = h.state();
    assert!(!a.focus && a.show_project && !a.show_right && !a.show_bottom);

    // the bottom panel is closed, so a finished build shows a note; a click opens the Build tab
    h.state_mut().bottom = Bottom::Problems;
    key(&mut h, Modifiers::CTRL | Modifiers::SHIFT, Key::R);
    wait(&mut h, "build", |a| {
        a.gradle.is_none() && !a.toasts.is_empty()
    });
    steps(&mut h, 3);
    h.get_by_label_contains("assembleDebug finished in").click();
    steps(&mut h, 3);
    let a = h.state();
    assert!(a.show_bottom && a.bottom == Bottom::Build && a.toasts.is_empty());

    // with the Build tab on screen, the note would only cover it: none is shown
    key(&mut h, Modifiers::CTRL | Modifiers::SHIFT, Key::R);
    wait(&mut h, "second build", |a| {
        a.gradle.is_none() && a.console.iter().any(|l| l.contains("Gradle finished: OK"))
    });
    assert!(h.state().toasts.is_empty());

    // the editor head's pane buttons toggle too (they left the status bar)
    h.get_by_label("Preview").click();
    steps(&mut h, 2);
    assert!(h.state().show_right);
}

#[test]
fn e2e_welcome_screen_lists_recent_projects_and_opens_one() {
    let f = Fixture::new("welcome");
    save_setting("recent-projects", &f.root.to_string_lossy());
    let mut h = Harness::builder()
        .with_size([1440.0, 900.0])
        .build_eframe(|cc| App::new(cc, None));
    steps(&mut h, 3);
    h.get_by_label(&format!("{}  Open project…", ic::FOLDER_OPEN));
    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        let img = h.render().unwrap();
        img.save(Path::new(&dir).join("e2e-welcome.png")).unwrap();
    }
    let name = f.root.file_name().unwrap().to_string_lossy().into_owned();
    h.get_by_label(&name).click();
    wait(&mut h, "project", |a| {
        a.indexing.is_none() && a.project.is_some()
    });
    assert_eq!(h.state().project.as_ref().unwrap().root, f.root);
}

#[test]
fn e2e_kotlin_android_helpers_fixes_templates_new_file_variants_tests_and_manifest() {
    let f = Fixture::new("kotlin-helpers");
    let write = |rel: &str, text: &str| {
        let p = f.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    write(
        "app/build.gradle.kts",
        "plugins { id(\"com.android.application\") }\nandroid {\n    namespace = \"com.demo\"\n    defaultConfig { applicationId = \"com.demo.app\" }\n    buildTypes {\n        create(\"staging\") { }\n    }\n}\n",
    );
    write(
        "app/src/main/AndroidManifest.xml",
        "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\">\n    <application>\n        <activity android:name=\".MainActivity\" android:exported=\"true\">\n            <intent-filter>\n                <action android:name=\"android.intent.action.MAIN\" />\n                <category android:name=\"android.intent.category.LAUNCHER\" />\n            </intent-filter>\n        </activity>\n    </application>\n</manifest>\n",
    );
    write(
        "app/src/main/java/com/demo/MainActivity.kt",
        "package com.demo\n\nclass MainActivity : ComponentActivity()\n",
    );
    write(
        "app/src/main/java/com/demo/ui/Counter.kt",
        "package com.demo.ui\n\nimport androidx.compose.runtime.Composable\n\n@Composable\nfun Counter(label: String) {\n    val count = mutableStateOf(0)\n    Text(\"Hello there\")\n}\n",
    );
    write(
        "app/src/test/java/com/demo/MathTest.kt",
        "package com.demo\n\nclass MathTest {\n    @Test\n    fun adds() {}\n}\n",
    );
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    wait(&mut h, "manifest scan", |a| {
        a.res.component("com.demo.MainActivity").is_some()
    });

    // build variants of the app module, in the toolbar
    assert_eq!(h.state().variants, ["debug", "release", "staging"]);
    h.get_by_label("Build variant");

    // ⌥Enter on a Compose check: wrap in remember, with its import
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/Counter.kt"));
    place_cursor(&mut h, "mutableStateOf", 2);
    key(&mut h, Modifiers::ALT, Key::Enter);
    h.get_by_label("Wrap in remember { }");
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert!(
        tab(&h)
            .text
            .contains("val count = remember { mutableStateOf(0) }"),
        "{}",
        tab(&h).text
    );
    assert!(
        tab(&h)
            .text
            .contains("import androidx.compose.runtime.remember\n")
    );
    assert!(h.state().fix_popup.is_none());

    // extract a string: strings.xml gets it, the code uses stringResource and imports the module's R
    place_cursor(&mut h, "Hello there", 3);
    key(&mut h, Modifiers::ALT, Key::Enter);
    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        steps(&mut h, 3);
        h.render()
            .unwrap()
            .save(Path::new(&dir).join("e2e-quick-fix.png"))
            .unwrap();
    }
    h.get_by_label("Extract string resource `hello_there`")
        .click();
    steps(&mut h, 3);
    let text = tab(&h).text.clone();
    assert!(
        text.contains("Text(stringResource(R.string.hello_there))"),
        "{text}"
    );
    assert!(
        text.contains("import com.demo.R\n")
            && text.contains("import androidx.compose.ui.res.stringResource\n")
    );
    let strings = std::fs::read_to_string(f.path("app/src/main/res/values/strings.xml")).unwrap();
    assert!(
        strings.contains("<string name=\"hello_there\">Hello there</string>"),
        "{strings}"
    );

    // a live template from the completion list: comp + Tab
    let end = tab(&h).text.len();
    h.state_mut()
        .tabs
        .iter_mut()
        .for_each(|t| t.goto = Some(t.text.len()));
    steps(&mut h, 3);
    assert_eq!(tab(&h).cursor, end);
    type_text(&mut h, "\n");
    type_text(&mut h, "comp");
    key(&mut h, Modifiers::NONE, Key::Tab);
    let text = tab(&h).text.clone();
    assert!(
        text.ends_with("@Composable\nfun (modifier: Modifier = Modifier) {\n}"),
        "{text}"
    );
    assert!(text.contains("import androidx.compose.ui.Modifier\n"));
    let t = tab(&h);
    assert!(
        t.text[..t.cursor].ends_with("fun "),
        "the cursor waits for the name"
    );

    // ▶ on a JUnit test runs it with Gradle for the variant; with the bottom panel hidden a note says how it went
    key(&mut h, Modifiers::COMMAND, Key::Num4);
    assert!(!h.state().show_bottom);
    open(&mut h, &f.path("app/src/test/java/com/demo/MathTest.kt"));
    h.get_by_label("Run test").click();
    wait(&mut h, "gradle", |a| {
        a.gradle.is_none()
            && !a.console.is_empty()
            && a.console.iter().any(|l| l.starts_with("Gradle finished"))
    });
    assert_eq!(
        h.state().console[0],
        "> ./gradlew :app:testDebugUnitTest --tests com.demo.MathTest.adds"
    );
    steps(&mut h, 2);
    h.get_by_label_contains("Tests passed in");
    h.get_by_label("Run all tests");

    // the launcher Activity links to its manifest entry
    open(
        &mut h,
        &f.path("app/src/main/java/com/demo/MainActivity.kt"),
    );
    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        steps(&mut h, 3);
        h.render()
            .unwrap()
            .save(Path::new(&dir).join("e2e-manifest-chip.png"))
            .unwrap();
    }
    h.get_by_label_contains("Launcher activity").click();
    steps(&mut h, 3);
    assert!(tab(&h).path.ends_with("AndroidManifest.xml"));
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("<activity android:name=\".MainActivity\""));

    // ⌘N: a ViewModel next to the open file, with its package
    open(
        &mut h,
        &f.path("app/src/main/java/com/demo/MainActivity.kt"),
    );
    key(&mut h, Modifiers::COMMAND, Key::N);
    h.get_by_label("package com.demo");
    type_text(&mut h, "Home");
    h.get_by_label("ViewModel (with UI state)").click();
    steps(&mut h, 2);
    h.get_by_label("→ HomeViewModel.kt");
    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        steps(&mut h, 3);
        h.render()
            .unwrap()
            .save(Path::new(&dir).join("e2e-new-file.png"))
            .unwrap();
    }
    h.get_by_label("Create").click();
    steps(&mut h, 3);
    let vm = f.path("app/src/main/java/com/demo/HomeViewModel.kt");
    assert!(tab(&h).path.ends_with("HomeViewModel.kt"));
    assert!(
        std::fs::read_to_string(&vm)
            .unwrap()
            .starts_with("package com.demo\n\nimport androidx.lifecycle.ViewModel\n")
    );
    // an Activity goes into the manifest too
    key(&mut h, Modifiers::COMMAND, Key::N);
    type_text(&mut h, "Settings");
    h.get_by_label("Activity (Compose, added to the manifest)")
        .click();
    steps(&mut h, 2);
    h.get_by_label("Create").click();
    steps(&mut h, 3);
    assert!(
        f.path("app/src/main/java/com/demo/SettingsActivity.kt")
            .exists()
    );
    let manifest = std::fs::read_to_string(f.path("app/src/main/AndroidManifest.xml")).unwrap();
    assert!(
        manifest.contains("android:name=\"com.demo.SettingsActivity\""),
        "{manifest}"
    );
    // an existing name is refused
    key(&mut h, Modifiers::COMMAND, Key::N);
    type_text(&mut h, "Settings");
    h.get_by_label("Activity (Compose, added to the manifest)")
        .click();
    h.get_by_label("Create").click();
    steps(&mut h, 2);
    h.get_by_label("SettingsActivity.kt is there already");
}

#[test]
fn e2e_hilt_links_lint_in_problems_translations_emulator_and_deep_links() {
    let f = Fixture::new("android-tools");
    let write = |rel: &str, text: &str| {
        let p = f.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    write(
        "app/build.gradle.kts",
        "plugins { id(\"com.android.application\") }\nandroid {\n    namespace = \"com.demo\"\n    defaultConfig { applicationId = \"com.demo.app\" }\n}\n",
    );
    write(
        "app/src/main/AndroidManifest.xml",
        "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\">\n    <application>\n        <activity android:name=\".MainActivity\">\n            <intent-filter>\n                <action android:name=\"android.intent.action.VIEW\" />\n                <data android:scheme=\"demo\" android:host=\"home\" />\n            </intent-filter>\n        </activity>\n    </application>\n</manifest>\n",
    );
    write(
        "app/src/main/java/com/demo/di/AppModule.kt",
        "package com.demo.di\n\n@Module\nobject AppModule {\n    @Provides\n    fun provideRepo(): Repo = RealRepo()\n}\n",
    );
    write(
        "app/src/main/java/com/demo/HomeViewModel.kt",
        "package com.demo\n\n@HiltViewModel\nclass HomeViewModel @Inject constructor(private val repo: Repo) : ViewModel()\n",
    );
    write(
        "app/src/main/java/com/demo/HomeFragment.kt",
        "package com.demo\n\nclass HomeFragment : Fragment() {\n    @Inject lateinit var repo: Repo\n}\n",
    );
    write(
        "app/src/main/res/values/strings.xml",
        "<resources>\n    <string name=\"hello\">Hello</string>\n    <string name=\"bye\">Bye</string>\n    <string name=\"brand\" translatable=\"false\">Demo</string>\n</resources>\n",
    );
    write(
        "app/src/main/res/values-hi/strings.xml",
        "<resources>\n    <string name=\"hello\">Namaste</string>\n</resources>\n",
    );
    // a Gradle whose lint and detekt tasks write their reports
    write(
        "gradlew",
        "#!/bin/sh\necho \"> Task $1\"\ncase \"$1\" in\n  lint) mkdir -p app/build/reports && printf '<issues>\\n<issue id=\"HardcodedText\" severity=\"Warning\" message=\"Hardcoded string &quot;Hi&quot;\">\\n<location file=\"app/src/main/java/com/demo/HomeFragment.kt\" line=\"3\" column=\"5\"/>\\n</issue>\\n</issues>\\n' > app/build/reports/lint-results-debug.xml;;\n  detekt) mkdir -p app/build/reports/detekt && printf '<checkstyle>\\n<file name=\"app/src/main/java/com/demo/HomeFragment.kt\">\\n<error line=\"4\" column=\"5\" severity=\"error\" message=\"Too long.\" source=\"detekt.LongMethod\"/>\\n</file>\\n</checkstyle>\\n' > app/build/reports/detekt/detekt.xml;;\nesac\necho 'BUILD SUCCESSFUL'\n",
    );
    let emulator_log = f.path("emulator-calls.txt");
    write(
        "fake-emulator",
        &format!(
            "#!/bin/sh\nif [ \"$1\" = -list-avds ]; then echo 'INFO    | Storing crashdata'; echo Pixel_8_API_35; else echo \"$@\" >> '{}'; fi\n",
            emulator_log.display()
        ),
    );
    for x in ["gradlew", "fake-emulator"] {
        std::process::Command::new("chmod")
            .arg("+x")
            .arg(f.path(x))
            .status()
            .unwrap();
    }
    let adb_log = f.path("adb-calls.txt");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_adb.sh");
    // SAFETY: tests run one at a time (SERIAL), so no other thread reads the environment now.
    unsafe {
        std::env::set_var("DROID_LITE_ADB", &script);
        std::env::set_var("FAKE_ADB_LOG", &adb_log);
        std::env::set_var("DROID_LITE_EMULATOR", f.path("fake-emulator"));
    }
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    wait(&mut h, "manifest scan", |a| !a.res.links.is_empty());
    assert_eq!(h.state().res.links, ["demo://home"]);

    // Hilt: the provider lists where Repo is injected; the injected places link back to it
    open(
        &mut h,
        &f.path("app/src/main/java/com/demo/di/AppModule.kt"),
    );
    let texts = |h: &Harness<'static, App>| -> Vec<String> {
        lenses(h).into_iter().flat_map(|(_, t)| t).collect()
    };
    // the links come from the worker's pass over the file
    for _ in 0..500 {
        if !texts(&h).is_empty() {
            break;
        }
        steps(&mut h, 1);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(texts(&h), ["Injected in 2 places"]);
    h.get_by_label("Injected in 2 places").click();
    steps(&mut h, 3);
    assert_eq!(h.state().search.as_ref().map(|s| s.pinned.len()), Some(2));
    key(&mut h, Modifiers::NONE, Key::Escape);
    open(
        &mut h,
        &f.path("app/src/main/java/com/demo/HomeViewModel.kt"),
    );
    // the links come from the worker's pass over the file
    for _ in 0..500 {
        if !texts(&h).is_empty() {
            break;
        }
        steps(&mut h, 1);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(texts(&h), ["Dependencies: Repo"]);
    h.get_by_label("Dependencies: Repo").click();
    steps(&mut h, 3);
    assert!(
        tab(&h).path.ends_with("AppModule.kt"),
        "one provider opens at once"
    );
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("provideRepo"));
    open(
        &mut h,
        &f.path("app/src/main/java/com/demo/HomeFragment.kt"),
    );
    assert_eq!(texts(&h), ["Provided by provideRepo"]);

    // lint and detekt reports land in Problems
    for task in ["lint", "detekt"] {
        h.state_mut().gradle_task = task.into();
        let ctx = h.ctx.clone();
        h.state_mut().run(Action::RunTask, &ctx);
        wait(&mut h, task, |a| {
            a.gradle.is_none() && a.console.iter().any(|l| l.starts_with("Gradle finished"))
        });
    }
    steps(&mut h, 3);
    let problems = &h.state().build_problems[&f.path("app/src/main/java/com/demo/HomeFragment.kt")];
    assert_eq!(
        problems,
        &[(4, 5, 1, "[detekt LongMethod] Too long.".to_string())],
        "only the last run's report"
    );
    assert_eq!(h.state().bottom, Bottom::Problems);
    h.get_by_label_contains("[detekt LongMethod] Too long.");
    h.state_mut().gradle_task = "lint".into();
    let ctx = h.ctx.clone();
    h.state_mut().run(Action::RunTask, &ctx);
    wait(&mut h, "lint again", |a| {
        a.gradle.is_none() && a.console.iter().any(|l| l.starts_with("Gradle finished"))
    });
    steps(&mut h, 3);
    h.get_by_label_contains("[lint HardcodedText] Hardcoded string \"Hi\"");

    // translations: the missing Hindi `bye` is marked; typing it writes values-hi
    let ctx = h.ctx.clone();
    h.state_mut().run(Action::Translations, &ctx);
    steps(&mut h, 3);
    h.get_by_label("3 strings · 1 language · 1 missing");
    h.get_by_label("not translated");
    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        steps(&mut h, 3);
        h.render()
            .unwrap()
            .save(Path::new(&dir).join("e2e-translations.png"))
            .unwrap();
    }

    h.get_by_label("missing").click();
    steps(&mut h, 3);
    type_text(&mut h, "Alvida");
    key(&mut h, Modifiers::NONE, Key::Enter);
    steps(&mut h, 3);
    let hi = std::fs::read_to_string(f.path("app/src/main/res/values-hi/strings.xml")).unwrap();
    assert!(hi.contains("<string name=\"bye\">Alvida</string>"), "{hi}");
    wait(&mut h, "rescan", |a| a.res.get("string", "bye").len() == 2);
    steps(&mut h, 3);
    h.get_by_label("3 strings · 1 language · 0 missing");
    h.state_mut().translations.open = false;

    // the device picker lists the emulators and starts one
    h.get_by_label("Run device").click();
    steps(&mut h, 3);
    h.get_by_label(&format!("{}  Pixel_8_API_35", ic::PLAY))
        .click();
    steps(&mut h, 3);
    wait(&mut h, "emulator started", |_| emulator_log.exists());
    assert_eq!(
        std::fs::read_to_string(&emulator_log).unwrap().trim(),
        "-avd Pixel_8_API_35"
    );

    // a deep link from the manifest opens in the app on the device
    h.get_by_label("Run device").click();
    steps(&mut h, 3);
    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        steps(&mut h, 3);
        h.render()
            .unwrap()
            .save(Path::new(&dir).join("e2e-device-picker.png"))
            .unwrap();
    }
    h.get_by_label("Open a deep link…").click();
    steps(&mut h, 3);
    h.get_by_label("Open on the device").click();
    wait(&mut h, "link opened", |a| {
        a.status.starts_with("Opened demo://home")
    });
    unsafe {
        std::env::remove_var("FAKE_ADB_LOG");
        std::env::remove_var("DROID_LITE_EMULATOR");
    }
    let log = std::fs::read_to_string(&adb_log).unwrap();
    assert!(
        log.contains(
            "shell am start -W -a android.intent.action.VIEW -d 'demo://home' com.demo.app.debug"
        ),
        "{log}"
    );
}

/// The ⌘-hover count of `User`: by the declaration it means once the file is read, by name before.
fn user_usages(h: &Harness<'static, App>) -> Option<Vec<FoundLine>> {
    h.state()
        .usages
        .iter()
        .find(|(k, _)| *k == "User" || k.starts_with("User\u{0}"))
        .and_then(|(_, u)| u.1.clone())
}

#[test]
fn e2e_usages_drop_a_file_deleted_on_disk() {
    let f = Fixture::new("deleted-use");
    let write = |rel: &str, text: &str| std::fs::write(f.path(rel), text).unwrap();
    write(
        "app/src/main/java/com/demo/data/Dao.kt",
        "package com.demo.data\n\ninterface Dao {\n    fun insert(u: User)\n}\n",
    );
    for name in ["A", "B"] {
        write(
            &format!("app/src/main/java/com/demo/data/{name}.kt"),
            &format!(
                "package com.demo.data\n\nclass {name}(val dao: Dao) {{\n    fun go(u: User) = dao.insert(u)\n}}\n"
            ),
        );
    }
    let mut h = f.harness();
    let b = f.path("app/src/main/java/com/demo/data/B.kt");
    open(&mut h, &b);
    let at = tab(&h).text.find("dao.insert").unwrap() + 4;
    let count = |h: &mut Harness<'static, App>| {
        for _ in 0..500 {
            if let Some(v) = h.state_mut().usages_of("insert", at) {
                let mut v: Vec<String> = v.iter().map(|l| l.path.display().to_string()).collect();
                v.sort();
                return v;
            }
            steps(h, 1);
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("no usages");
    };
    assert_eq!(count(&mut h).len(), 3, "the declaration, A and B");
    std::fs::remove_file(f.path("app/src/main/java/com/demo/data/A.kt")).unwrap();
    wait(&mut h, "the delete is seen", |a| {
        a.project
            .as_ref()
            .is_some_and(|p| p.files.iter().all(|x| !x.ends_with("A.kt")))
    });
    let left = count(&mut h);
    assert!(left.iter().all(|p| !p.ends_with("A.kt")), "{left:?}");
    assert_eq!(left.len(), 2);
}

#[test]
fn e2e_usages_of_a_member_skip_same_named_members_of_other_classes() {
    let f = Fixture::new("same-name");
    let write = |rel: &str, text: &str| {
        let p = f.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    write(
        "app/src/main/java/com/demo/data/UserDao.kt",
        "package com.demo.data\n\ninterface UserDao {\n    fun insert(u: User)\n}\n",
    );
    write(
        "app/src/main/java/com/demo/data/Cache.kt",
        "package com.demo.data\n\nclass Cache {\n    fun insert(k: String) {}\n}\n",
    );
    write(
        "app/src/main/java/com/demo/data/Saver.kt",
        "package com.demo.data\n\nclass Saver(private val dao: UserDao, private val cache: Cache) {\n    fun save(u: User) {\n        dao.insert(u)\n        cache.insert(\"k\")\n    }\n}\n",
    );
    let mut h = f.harness();
    let saver = f.path("app/src/main/java/com/demo/data/Saver.kt");
    open(
        &mut h,
        &f.path("app/src/main/java/com/demo/data/UserDao.kt"),
    );
    place_cursor(&mut h, "insert", 0);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::G);
    wait(&mut h, "references", |a| {
        a.find_rx.is_none() && !a.found.is_empty()
    });
    let mut texts: Vec<String> = h
        .state()
        .found
        .iter()
        .map(|l| l.text.trim().to_string())
        .collect();
    texts.sort();
    assert_eq!(
        texts,
        ["dao.insert(u)", "fun insert(u: User)"],
        "not cache.insert"
    );
    // ⌘-hover counts the same way, and from a use it knows which insert is meant
    open(&mut h, &saver);
    let at = tab(&h).text.find("cache.insert").unwrap() + 6;
    for _ in 0..500 {
        if h.state_mut().usages_of("insert", at).is_some() {
            break;
        }
        steps(&mut h, 1);
        std::thread::sleep(Duration::from_millis(10));
    }
    let found: Vec<String> = h
        .state_mut()
        .usages_of("insert", at)
        .unwrap()
        .iter()
        .map(|l| l.text.trim().to_string())
        .collect();
    let mut found = found;
    found.sort();
    assert_eq!(found, ["cache.insert(\"k\")", "fun insert(k: String) {}"]);
    // rename without kotlin-lsp: the other class's insert is listed, but unticked
    open(&mut h, &f.path("app/src/main/java/com/demo/data/Cache.kt"));
    place_cursor(&mut h, "insert", 0);
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::R);
    for _ in 0.."insert".len() {
        key(&mut h, Modifiers::NONE, Key::Backspace);
    }
    type_text(&mut h, "put");
    key(&mut h, Modifiers::NONE, Key::Enter);
    wait(&mut h, "rename preview", |a| {
        matches!(a.refactor, Some(refactor_ui::Refactor::Preview(_)))
    });
    let Some(refactor_ui::Refactor::Preview(p)) = &h.state().refactor else {
        unreachable!()
    };
    let mut lines = p.lines();
    lines.sort();
    assert_eq!(
        lines,
        [
            ("cache.[put](\"k\")".to_string(), true),
            ("dao.[put](u)".to_string(), false),
            ("fun [put](k: String) {}".to_string(), true),
            ("fun [put](u: User)".to_string(), false),
        ]
    );
    // an unsaved use counts too: the count reads open tabs, not the files on disk
    h.state_mut().refactor = None;
    open(&mut h, &saver);
    place_cursor(&mut h, "cache.insert", 0);
    type_text(&mut h, "cache.insert(\"j\"); ");
    h.state_mut().settle(true);
    let at = tab(&h).text.find("cache.insert").unwrap() + 6;
    for _ in 0..500 {
        if h.state_mut().usages_of("insert", at).is_some() {
            break;
        }
        steps(&mut h, 1);
        std::thread::sleep(Duration::from_millis(10));
    }
    let found = h.state_mut().usages_of("insert", at).unwrap().len();
    assert_eq!(found, 3, "the unsaved cache.insert(\"j\") is counted");
}

/// UX audit (not a check): renders every main screen and state at three widths in both themes into
/// `DROID_LITE_AUDIT_DIR`. `DROID_LITE_AUDIT_PROJECT` adds a real project (opened read-only).
/// Run: DROID_LITE_AUDIT_DIR=/tmp/a cargo test --release e2e_ux_audit -- --ignored --test-threads=1
#[test]
#[ignore]
fn e2e_ux_audit() {
    let Ok(dir) = std::env::var("DROID_LITE_AUDIT_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = Fixture::new("audit");
    let mut projects: Vec<(&str, Option<PathBuf>, Option<PathBuf>)> = vec![
        ("empty", None, None),
        (
            "small",
            Some(f.root.clone()),
            Some(f.path("app/src/main/java/com/demo/ui/UserCard.kt")),
        ),
    ];
    if let Ok(p) = std::env::var("DROID_LITE_AUDIT_PROJECT") {
        let file = std::env::var("DROID_LITE_AUDIT_FILE")
            .ok()
            .map(PathBuf::from);
        projects.push(("real", Some(PathBuf::from(p)), file));
    }
    for (name, root, file) in projects {
        for width in [1280.0, 1600.0, 1920.0] {
            for light in [false, true] {
                let r = root.clone();
                let mut h = Harness::builder()
                    .with_size([width, 900.0])
                    .build_eframe(move |cc| App::new(cc, r));
                h.state_mut().settings.light = light;
                let ctx = h.ctx.clone();
                h.state().settings.apply(&ctx);
                if root.is_some() {
                    wait(&mut h, "index", |a| {
                        a.indexing.is_none() && a.index.read().symbol_count() > 0
                    });
                }
                if let Some(file) = &file {
                    open(&mut h, file);
                }
                steps(&mut h, 8);
                let theme = if light { "light" } else { "dark" };
                let shot = |h: &mut Harness<'static, App>, state: &str| {
                    steps(h, 4);
                    let img = h.render().expect("render needs the wgpu feature");
                    img.save(dir.join(format!("{name}-{}-{theme}-{state}.png", width as u32)))
                        .unwrap();
                };
                shot(&mut h, "1-main");
                if root.is_none() {
                    continue;
                }
                // the Code room's panes on demand: Files, then Preview
                h.state_mut().show_project = true;
                shot(&mut h, "1b-files");
                h.state_mut().show_project = false;
                h.state_mut().right = Right::Compose;
                h.state_mut().show_right = true;
                shot(&mut h, "1c-preview");
                h.state_mut().right = Right::Changes;
                h.state_mut().show_right = true;
                shot(&mut h, "2-current-changes");
                h.state_mut().right = Right::Compose;
                for (i, b) in [
                    Bottom::Build,
                    Bottom::Find,
                    Bottom::Logcat,
                    Bottom::Tests,
                    Bottom::Performance,
                ]
                .into_iter()
                .enumerate()
                {
                    h.state_mut().bottom = b;
                    h.state_mut().show_bottom = true;
                    shot(&mut h, &format!("3{}-bottom-{b:?}", i + 1).to_lowercase());
                }
                h.state_mut().go_room(super::rail::Room::Review);
                shot(&mut h, "39-room-review");
                h.state_mut().go_room(super::rail::Room::Code);
                h.state_mut().bottom = Bottom::Problems;
                if width as u32 == 1600 {
                    h.get_by_label("Help").click();
                    shot(&mut h, "4-help-menu");
                    key(&mut h, Modifiers::NONE, Key::Escape);
                    key(&mut h, Modifiers::COMMAND, Key::O);
                    type_text(&mut h, "Card");
                    shot(&mut h, "5-search");
                    key(&mut h, Modifiers::NONE, Key::Escape);
                }
            }
        }
    }
}

#[test]
fn e2e_panel_sizes_stay_over_tabs_change_by_drag_and_survive_a_restart() {
    let f = Fixture::new("panelsize");
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    open(&mut h, &card);
    h.state_mut().show_bottom = true;
    h.state_mut().show_right = true;
    steps(&mut h, 4);
    // where each panel ends: the editor tab's × (left), the Compose tab (right), the Performance tab (bottom)
    let edges = |h: &Harness<'static, App>| {
        (
            h.get_by_label(ic::X).rect().left(),
            h.get_by_label(&format!("{}  Compose", ic::CUBE)).rect().left(),
            h.get_by_label(&format!("{}  Performance", ic::GAUGE)).rect().top(),
        )
    };
    let first = edges(&h);
    // a one-line tab, a tall one and a wide list: the panels keep their size
    for b in [
        Bottom::Problems,
        Bottom::Build,
        Bottom::Find,
        Bottom::Logcat,
        Bottom::Tests,
        Bottom::Performance,
        Bottom::Problems,
    ] {
        h.state_mut().bottom = b;
        steps(&mut h, 4);
        assert_eq!(edges(&h), first, "{b:?} moved a panel edge");
    }
    let item = |n, t: &str| crate::git::PrItem {
        number: n,
        title: t.into(),
        author: "ana".into(),
        draft: false,
        url: String::new(),
        review: String::new(),
        approvals: 0,
        head: String::new(),
        head_oid: String::new(),
    };
    h.state_mut().prs.lists.insert(
        crate::git::PrFilter::Mine,
        Ok(vec![item(7, "A pull request title much longer than the panel is wide, so it would push the edge")]),
    );
    h.get_by_label(&format!("{}  Pull requests", ic::GIT_PULL_REQUEST)).click();
    steps(&mut h, 4);
    assert_eq!(edges(&h), first, "the Pull requests tab moved a panel edge");
    h.get_by_label(&format!("{}  Project", ic::TREE_STRUCTURE)).click();
    h.state_mut().right = Right::Changes;
    steps(&mut h, 4);
    assert_eq!(edges(&h), first, "Current changes moved a panel edge");
    h.state_mut().right = Right::Compose;
    steps(&mut h, 4);
    // dragging the left panel's edge 60 pt to the right changes it, and it is saved
    let edge = egui::pos2(super::rail::WIDTH + h.state().settings.panels[1], 400.0); // right of the rail
    h.event(Event::PointerMoved(edge));
    h.event(Event::PointerButton { pos: edge, button: egui::PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE });
    steps(&mut h, 1);
    for dx in [20.0, 40.0, 60.0] {
        h.event(Event::PointerMoved(edge + egui::vec2(dx, 0.0)));
        steps(&mut h, 1);
    }
    let end = edge + egui::vec2(60.0, 0.0);
    h.event(Event::PointerButton { pos: end, button: egui::PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE });
    steps(&mut h, 4);
    let left = h.state().settings.panels[1];
    assert!((left - 320.0).abs() < 2.0, "the drag set the width: {left}");
    let moved = edges(&h);
    assert!((moved.0 - first.0 - 60.0).abs() < 2.0, "{first:?} -> {moved:?}");
    let saved = std::fs::read_to_string(f.config.join("settings.json")).unwrap();
    assert!(saved.contains("\"panels\""), "{saved}");
    // a narrow window caps the left panel; wide again, a drag that did not start on an edge saves nothing
    h.set_size(egui::vec2(700.0, 900.0));
    steps(&mut h, 4);
    h.set_size(egui::vec2(1440.0, 900.0));
    steps(&mut h, 4);
    // wide again, the stored width is shown again (egui's own copy kept the cut one)
    assert!((edges(&h).0 - moved.0).abs() < 1.0, "{moved:?} -> {:?}", edges(&h));
    let from = egui::pos2(800.0, 300.0);
    h.event(Event::PointerMoved(from));
    h.event(Event::PointerButton { pos: from, button: egui::PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE });
    steps(&mut h, 1);
    h.event(Event::PointerMoved(from + egui::vec2(0.0, 40.0)));
    steps(&mut h, 1);
    h.event(Event::PointerButton { pos: from + egui::vec2(0.0, 40.0), button: egui::PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE });
    steps(&mut h, 4);
    assert!((h.state().settings.panels[1] - left).abs() < 0.5, "the capped width was not saved: {:?}", h.state().settings.panels);
    // a restart keeps all three sizes (bottom and right set as a drag would)
    h.state_mut().settings.panels = [200.0, left, 380.0];
    h.state().settings.save();
    drop(h);
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    open(&mut h, &card);
    h.state_mut().show_bottom = true;
    h.state_mut().show_right = true;
    steps(&mut h, 4);
    let after = edges(&h);
    assert!((after.0 - moved.0).abs() < 1.0, "left after a restart: {moved:?} -> {after:?}");
    assert!((first.1 - after.1 - 40.0).abs() < 1.0, "right after a restart: {first:?} -> {after:?}");
    assert!((first.2 - after.2 - 40.0).abs() < 1.0, "bottom after a restart: {first:?} -> {after:?}");
    // the lowest bottom panel for the small window below
    h.state_mut().settings.panels[0] = 160.0;
    h.state().settings.save();
    // a small window caps the panels, and the cut size is not saved as the user's
    drop(h);
    let root = f.root.clone();
    let mut h = Harness::builder()
        .with_size([700.0, 500.0])
        .build_eframe(move |cc| App::new(cc, Some(root)));
    open_panels(&mut h); // the old start: all three panels open
    wait(&mut h, "index", |a| a.indexing.is_none() && a.index.read().symbol_count() > 0);
    open(&mut h, &card);
    h.state_mut().show_bottom = true;
    h.state_mut().show_right = true;
    steps(&mut h, 4);
    // the × sits as far right of the panel edge as in the first window (default width 260)
    let x = h.get_by_label(ic::X).rect().left() - (first.0 - 260.0);
    assert!(x <= 700.0 * 0.4 + 1.0, "the left panel is capped: edge at {x}");
    click_at(&mut h, egui::pos2(500.0, 200.0), egui::PointerButton::Primary);
    assert!((h.state().settings.panels[1] - left).abs() < 0.5, "a small window kept the stored width");
    // the bottom panel at its smallest (160 pt) still reaches every button of an empty tab: it scrolls
    h.state_mut().bottom = Bottom::Tests;
    steps(&mut h, 4);
    let reload = format!("{}  Reload", ic::ARROW_COUNTER_CLOCKWISE);
    h.get_by_label(&reload).scroll_to_me();
    steps(&mut h, 6);
    let r = h.get_by_label(&reload).rect();
    let status = h.get_by_label("Built-in index").rect().top();
    assert!(r.bottom() <= status, "Reload {r:?} is above the status bar at {status}");
    let plugins_before = h.state().tests.plugins.len();
    h.get_by_label(&reload).click();
    steps(&mut h, 3);
    assert_eq!(h.state().tests.plugins.len(), plugins_before, "Reload was clicked and found none");
}

/// The rail (it took the old toolbar's place): at every window size its rooms and controls are all
/// there, none overlaps another or leaves the rail, and a long branch name is cut to fit.
#[test]
fn e2e_rail_items_never_overlap_at_any_size() {
    let f = Fixture::new("rail");
    for (width, height) in [(1024.0, 700.0), (1280.0, 900.0), (1600.0, 900.0), (1920.0, 1080.0)] {
        let root = f.root.clone();
        let mut h = Harness::builder()
            .with_size([width, height])
            .build_eframe(move |cc| App::new(cc, Some(root)));
        wait(&mut h, "index", |a| {
            a.indexing.is_none() && a.index.read().symbol_count() > 0
        });
        h.state_mut().branch = Some(
            "narayansoni/gro-13003-android-remove-india-p2p-screens-and-rename-shared-p2p".into(),
        );
        steps(&mut h, 6); // the bottom part's place uses its height from the last frame
        let mut rects = Vec::new();
        for room in super::rail::Room::ALL {
            rects.push((room.name().to_string(), h.get_by_label(room.name()).rect()));
        }
        for label in ["Build variant", "Run device", "Help", "Settings"] {
            rects.push((label.to_string(), h.get_by_label(label).rect()));
        }
        rects.push(("App".into(), h.get_by_label(&format!("{}  App", ic::PLAY)).rect()));
        let project = h
            .query_all_by_label_contains("  ▾")
            .map(|n| n.rect())
            .find(|r| r.right() <= super::rail::WIDTH + 0.5)
            .expect("the project menu on the rail");
        rects.push(("project".into(), project));
        let branch = h
            .query_all_by_label_contains(ic::GIT_BRANCH)
            .map(|n| n.rect())
            .find(|r| r.right() <= super::rail::WIDTH + 0.5)
            .expect("the branch on the rail");
        rects.push(("branch".into(), branch));
        for (i, (a, ra)) in rects.iter().enumerate() {
            assert!(
                ra.left() >= -0.5 && ra.right() <= super::rail::WIDTH + 0.5 && ra.bottom() <= height + 0.5,
                "{width}x{height}: {a} is outside the rail ({ra:?})"
            );
            for (b, rb) in &rects[i + 1..] {
                assert!(!ra.intersects(*rb), "{width}x{height}: {a} {ra:?} overlaps {b} {rb:?}");
            }
        }
        assert!(
            h.query_by_label_contains("rename-shared-p2p").is_none(),
            "{width}x{height}: the branch name is cut to the rail"
        );
        // nothing of the old toolbar is left
        for gone in ["Search", "»"] {
            assert!(h.query_by_label(gone).is_none(), "{width}x{height}: {gone} is still there");
        }
    }
}

/// A room is a view of the panels: the rail marks the room the panels show, a click on a room
/// opens its tab or the pull requests, and the tab's old toolbar controls are in its head.
#[test]
fn e2e_rail_rooms_follow_the_panels_and_open_them() {
    use super::rail::Room;
    let f = Fixture::new("rooms");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    let selected = |h: &Harness<'static, App>| {
        Room::ALL
            .into_iter()
            .filter(|r| {
                let node = h.get_by_label(r.name());
                egui_kittest::kittest::NodeT::accesskit_node(&node).toggled()
                    == Some(egui::accesskit::Toggled::True)
            })
            .collect::<Vec<_>>()
    };
    h.state_mut().show_bottom = false;
    steps(&mut h, 2);
    assert_eq!(selected(&h), [Room::Code]);
    assert_eq!(h.state().room_state(Room::Build), "Not run");
    assert_eq!(h.state().room_state(Room::Find), "Shift Shift");

    // Build: its tab opens, with the Gradle task and Run task in its head
    h.get_by_label("Build").click();
    steps(&mut h, 2);
    assert!(h.state().show_bottom && h.state().bottom == Bottom::Build);
    assert_eq!(selected(&h), [Room::Build]);
    h.get_by_label("Gradle task");
    h.get_by_label(&format!("{}  Run task", ic::PLAY)).click();
    wait(&mut h, "build", |a| a.gradle.is_none() && a.build_done.is_some());
    assert_eq!(h.state().room_state(Room::Build), "Done");
    // a run that fails says how many compiler errors it found
    h.state_mut().gradle_task = "failingTask".into();
    h.get_by_label(&format!("{}  Run task", ic::PLAY)).click();
    wait(&mut h, "failed build", |a| a.gradle.is_none() && a.build_done == Some(Some(1)));
    assert_eq!(h.state().room_state(Room::Build), "1 error");
    // a Gradle that cannot start (wrapper not executable): Failed, and a toast from a closed panel
    let gw = f.root.join("gradlew");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&gw, std::fs::Permissions::from_mode(0o644)).unwrap();
    h.state_mut().go_room(Room::Code);
    let ctx = h.ctx.clone();
    h.state_mut().run_gradle("assembleDebug".into(), &ctx);
    steps(&mut h, 2);
    std::fs::set_permissions(&gw, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(h.state().room_state(Room::Build), "Failed");
    // the status line and the toast
    assert_eq!(h.query_all_by_label_contains("Could not start Gradle").count(), 2);
    h.state_mut().toasts.clear();
    h.state_mut().go_room(Room::Build);
    steps(&mut h, 2);

    // Device: Logcat, with the screenshot and record buttons
    h.get_by_label("Device").click();
    steps(&mut h, 2);
    assert_eq!(h.state().bottom, Bottom::Logcat);
    h.get_by_label(ic::CAMERA);

    // a panel opened another way moves the rail with it
    h.state_mut().bottom = Bottom::Performance;
    steps(&mut h, 2);
    assert_eq!(selected(&h), [Room::Speed]);

    // focus mode keeps the rail (as the old toolbar stayed): Code is marked, a room click leaves it
    h.state_mut().focus = true;
    steps(&mut h, 2);
    assert_eq!(selected(&h), [Room::Code]);
    h.get_by_label(&format!("{}  App", ic::PLAY));
    h.get_by_label("Speed").click();
    steps(&mut h, 2);
    assert!(!h.state().focus && h.state().show_bottom);
    assert_eq!(selected(&h), [Room::Speed]);

    // Review: the pull requests in the sidebar; Code closes the bottom panel and the list
    h.get_by_label("Review").click();
    steps(&mut h, 2);
    assert!(h.state().prs.shown && h.state().show_project && !h.state().show_bottom);
    assert_eq!(selected(&h), [Room::Review]);
    h.get_by_label("Code").click();
    steps(&mut h, 2);
    assert!(!h.state().prs.shown && !h.state().show_bottom);
    assert_eq!(h.state().bottom, Bottom::Problems, "Logcat and test watchers stop with the panel");
    assert_eq!(selected(&h), [Room::Code]);
    // a build started from the Code room keeps the panel closed and tells its end in a toast
    let ctx = h.ctx.clone();
    h.state_mut().run_gradle("assembleDebug".into(), &ctx);
    steps(&mut h, 2);
    assert!(!h.state().show_bottom && h.state().bottom == Bottom::Build);
    assert_eq!(selected(&h), [Room::Code]);
    wait(&mut h, "build toast", |a| a.gradle.is_none() && !a.toasts.is_empty());
    // a search has no toast: its list opens the panel on Find
    h.state_mut().search_project("UserCard".into(), true, None, None, &ctx);
    steps(&mut h, 2);
    assert!(h.state().show_bottom && h.state().bottom == Bottom::Find);
    assert_eq!(selected(&h), [Room::Find]);
    h.get_by_label("Code").click();
    steps(&mut h, 2);

    // Find with nothing found opens the search, as the old search box did
    wait(&mut h, "the search above ended", |a| a.find_rx.is_none());
    h.state_mut().found.clear();
    h.get_by_label("Find").click();
    steps(&mut h, 2);
    assert!(h.state().search.is_some() && h.state().bottom == Bottom::Find);

    // back, forward and Refactor are in the editor's tab row
    h.get_by_label(ic::ARROW_LEFT);
    h.get_by_label(ic::ARROW_RIGHT);
    h.get_by_label("Refactor");

    // no project open: the rail still has Help and Settings, and no rooms. A fresh settings folder,
    // or the app reopens the fixture as the last project (the fixture holds the SERIAL lock)
    let empty = std::env::temp_dir().join(format!("droid-lite-cfg-railnone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&empty);
    // SAFETY: the fixture above holds the SERIAL lock, so no other test reads the environment
    unsafe { std::env::set_var("DROID_LITE_CONFIG_DIR", &empty) };
    let mut w = Harness::builder()
        .with_size([1280.0, 800.0])
        .build_eframe(|cc| App::new(cc, None));
    steps(&mut w, 3);
    w.get_by_label("Help");
    w.get_by_label("Settings");
    w.get_by_label("Run device"); // the device and its captures, as in the old toolbar
    w.get_by_label(ic::CAMERA);
    assert!(w.state().project.is_none() && w.query_by_label("Build").is_none());
}

/// Real preview check (not run by default): opens `DROID_LITE_SHOT_PROJECT`, the Kotlin file
/// `DROID_LITE_SHOT_FILE`, presses Render previews with the real worker and base pack, and saves the
/// window to `DROID_LITE_SHOT_OUT` once the cards are there (up to 3 min). Headless, no window.
#[test]
#[ignore]
fn e2e_real_preview_shot() {
    let (Ok(project), Ok(file), Ok(out)) = (
        std::env::var("DROID_LITE_SHOT_PROJECT"),
        std::env::var("DROID_LITE_SHOT_FILE"),
        std::env::var("DROID_LITE_SHOT_OUT"),
    ) else {
        return;
    };
    let _f = Fixture::new("real-preview"); // the lock and a throwaway config dir
    // SAFETY: the SERIAL lock is held
    unsafe {
        std::env::remove_var("DROID_LITE_PREVIEW_WORKER");
        std::env::remove_var("DROID_LITE_PREVIEW_DIR");
        std::env::remove_var("DROID_LITE_MAC_GUARD");
        std::env::remove_var("DROID_LITE_GRADLE_HOME"); // the real Gradle cache, read only
    }
    let root = PathBuf::from(project);
    let mut h = Harness::builder()
        .with_size([1600.0, 1000.0])
        .build_eframe(move |cc| App::new(cc, Some(root)));
    wait(&mut h, "index", |a| {
        a.indexing.is_none() && a.index.read().symbol_count() > 0
    });
    open(&mut h, Path::new(&file));
    steps(&mut h, 5);
    let started = std::time::Instant::now(); // drawn by itself once the file is open
    let loading_out = std::env::var("DROID_LITE_SHOT_LOADING_OUT").ok();
    let mut loading_saved = false;
    while started.elapsed() < Duration::from_secs(180) {
        h.step();
        // DROID_LITE_SHOT_LOADING_OUT: the window while the loading cards show (1.5 s in)
        if let Some(o) = &loading_out
            && !loading_saved
            && h.state().previews.busy
            && started.elapsed() > Duration::from_millis(1500)
        {
            h.render().expect("render").save(o).unwrap();
            loading_saved = true;
        }
        if !h.state().previews.busy && !h.state().previews.cards.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let p = &h.state().previews;
    eprintln!(
        "preview: {:.1} s, note {:?}, cards {:?}",
        started.elapsed().as_secs_f32(),
        p.note,
        p.cards
            .iter()
            .map(|(n, c)| (n.clone(), c.as_ref().err().cloned()))
            .collect::<Vec<_>>()
    );
    steps(&mut h, 4);
    h.render()
        .expect("render needs the wgpu feature")
        .save(&out)
        .unwrap();
}

#[test]
fn e2e_tab_close_button_closes_the_tab() {
    let f = Fixture::new("tabclose");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/data/User.kt"));
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    assert_eq!(h.state().tabs.len(), 2);
    // the × of the active tab (UserCard.kt): the tab closes, the other stays
    let xs: Vec<_> = h.query_all_by_label(ic::X).collect();
    assert_eq!(xs.len(), 2, "one × per tab");
    xs[1].click();
    steps(&mut h, 3);
    assert_eq!(h.state().tabs.len(), 1, "the × closed its tab");
    assert!(h.state().tabs[0].path.ends_with("User.kt"));
    // ⌘W closes the active one too
    key(&mut h, Modifiers::COMMAND, Key::W);
    assert!(h.state().tabs.is_empty(), "⌘W closed the last tab");
}

#[test]
fn e2e_tab_of_a_deleted_file_closes() {
    let f = Fixture::new("tabgone");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &user);
    open(&mut h, &card);
    // UserCard.kt has an edit that was never saved, User.kt has none
    place_cursor(&mut h, "fun ", 0);
    type_text(&mut h, "// edit\n");
    std::fs::remove_file(&user).unwrap();
    std::fs::remove_file(&card).unwrap();
    wait(&mut h, "both tabs marked deleted", |a| {
        a.tabs.iter().filter(|t| t.deleted).count() == 2
    });
    let typed = tab(&h).text.clone();
    // the × of a deleted file's tab closes it, edited or not
    for _ in 0..2 {
        let xs: Vec<_> = h.query_all_by_label(ic::X).collect();
        xs[0].click();
        steps(&mut h, 3);
    }
    assert!(h.state().tabs.is_empty(), "{:?}", h.state().status);
    // the edits stay in local history
    assert_eq!(newest_version(&card), Some(typed));
    assert_eq!(
        newest_version(&user),
        None,
        "a tab without edits keeps nothing"
    );
}

#[test]
fn e2e_sidebar_pull_requests_open_a_file_diff_beside_the_editor() {
    let f = Fixture::new("prsidebar");
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    // gh needs GitHub: the lists and the PR's files come in as gh would send them
    let item = |n, t: &str| crate::git::PrItem {
        number: n,
        title: t.into(),
        author: "ana".into(),
        draft: false,
        url: String::new(),
        review: if n == 7 {
            "APPROVED".into()
        } else {
            String::new()
        },
        approvals: u32::from(n == 7) * 2,
        head: String::new(),
        head_oid: String::new(),
    };
    {
        let s = h.state_mut();
        s.prs
            .lists
            .insert(crate::git::PrFilter::Mine, Ok(vec![item(7, "Fix login")]));
        s.prs
            .lists
            .insert(crate::git::PrFilter::Review, Ok(vec![item(9, "Add cards")]));
    }
    h.get_by_label(&format!("{}  Pull requests", ic::GIT_PULL_REQUEST))
        .click();
    steps(&mut h, 3);
    assert!(h.query_by_label("#7 Fix login").is_some(), "your PRs first");
    // an approved PR shows it at a glance, and the Approved tab lists only those
    assert!(
        h.query_by_label("Approved by 2").is_some(),
        "approvals counted"
    );
    h.state_mut().prs.lists.insert(
        crate::git::PrFilter::Approved,
        Ok(vec![item(7, "Fix login")]),
    );
    h.get_by_label("Approved").click();
    steps(&mut h, 3);
    assert!(
        h.query_by_label("#7 Fix login").is_some(),
        "the approved filter"
    );
    h.get_by_label("Awaiting your review").click();
    steps(&mut h, 3);
    assert!(h.query_by_label("#7 Fix login").is_none());
    assert!(
        h.query_by_label("#9 Add cards").is_some(),
        "the review filter"
    );
    // an opened PR lists its files; a file's diff opens in the side panel, side by side
    let diff = "diff --git a/A.kt b/A.kt\n@@ -1 +1 @@\n-val a = 1\n+val a = 2\n";
    h.state_mut().prs.open = Some((9, Some(Ok(vec![("app/A.kt".into(), diff.into())]))));
    steps(&mut h, 3);
    h.get_by_label("A.kt").click();
    wait(&mut h, "diff panel", |a| {
        a.commit_lines()
            .is_some_and(|l| l.iter().any(|l| l == "+val a = 2"))
    });
    assert!(
        h.query_by_label("Side by side").is_some(),
        "docked panel, not a window"
    );
    key(&mut h, Modifiers::NONE, Key::Escape);
    assert!(h.state().commit_lines().is_none(), "Esc closes the diff");
    // back to the Project tree
    h.get_by_label(&format!("{}  Project", ic::TREE_STRUCTURE))
        .click();
    steps(&mut h, 2);
    assert!(!h.state().prs.shown);
}

/// Clicks the Check out button of the PR titled `title` (on the line below the title).
fn click_check_out(h: &mut Harness<'static, App>, title: &str) {
    steps(h, 2); // the layout settles first (a note above the list moves the rows)
    let y = h.get_by_label(title).rect().center().y;
    let pos = h
        .get_all_by_label("Check out")
        .map(|n| n.rect().center())
        .filter(|p| p.y > y)
        .min_by(|a, b| a.y.total_cmp(&b.y))
        .expect("a Check out button below the title");
    click_at(h, pos, egui::PointerButton::Primary);
}

#[test]
fn e2e_check_out_a_pull_request_from_the_sidebar() {
    let f = Fixture::new("prcheckout");
    let git = |args: &[&str]| crate::git::run(&f.root, args).unwrap();
    // the PR's branch: User.kt differs there
    let start = crate::git::branch(&f.root).unwrap();
    git(&["checkout", "-q", "-b", "pr-7"]);
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    std::fs::write(&user, USER_KT.replace("var age", "val age")).unwrap();
    git(&["commit", "-q", "-am", "PR 7"]);
    git(&["checkout", "-q", &start]);
    // a fake gh: lists PR 7 (branch pr-7), 8, and 9 from a fork whose branch has the name of
    // the current one but another commit; checks out 7, fails on 8 after making a branch
    let bin = std::env::temp_dir().join(format!("droid-lite-fake-gh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&bin);
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    let list = r#"[{"number":7,"title":"Fix login","headRefName":"pr-7","headRefOid":"'"$(git rev-parse pr-7)"'"},{"number":8,"title":"Add cards","headRefName":"pr-8","headRefOid":"1111111111111111111111111111111111111111"},{"number":9,"title":"Fork main","headRefName":"START","headRefOid":"2222222222222222222222222222222222222222"}]"#
        .replace("START", &start);
    std::fs::write(
        &gh,
        format!("#!/bin/sh\necho \"$*\" >> \"$0.log\"\ncase \"$1 $2 $3\" in\n  'pr list '*) echo '{list}';;\n  'pr checkout 7') git checkout -q pr-7;;\n  'pr checkout 8') git checkout -q -b pr-8-half; echo 'From github.com:demo/demo' >&2; echo 'GraphQL: Could not resolve to a PullRequest with the number of 8.' >&2; exit 1;;\n  *) exit 2;;\nesac\n"),
    )
    .unwrap();
    std::process::Command::new("chmod")
        .arg("+x")
        .arg(&gh)
        .status()
        .unwrap();
    // SAFETY: the SERIAL lock (held by the fixture) keeps other tests out of the environment.
    unsafe { std::env::set_var("DROID_LITE_GH", &gh) };
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    open(&mut h, &user);
    let checkout_done = |a: &App| {
        a.prs
            .note
            .as_ref()
            .is_some_and(|(t, _)| !t.starts_with("Checking"))
    };
    // the renamed right-panel tab
    assert!(
        h.query_by_label(&format!("{}  Pull request", ic::GIT_PULL_REQUEST))
            .is_none()
    );
    h.get_by_label(&format!("{}  Current changes", ic::GIT_PULL_REQUEST))
        .click();
    steps(&mut h, 3);
    assert_eq!(h.state().right, Right::Changes);
    h.get_by_label(&format!("{}  Pull requests", ic::GIT_PULL_REQUEST))
        .click();
    wait(
        &mut h,
        "the PR list from gh",
        |a| matches!(a.prs.lists.get(&crate::git::PrFilter::Mine), Some(Ok(l)) if l.len() == 3),
    );
    steps(&mut h, 3);
    assert!(h.query_by_label("#7 Fix login").is_some());
    assert!(
        h.query_by_label("● current").is_none(),
        "pr-7 is not checked out yet, and the fork's {start} is another commit"
    );
    let refused = |h: &mut Harness<'static, App>, title: &str| {
        h.state_mut().prs.note = None;
        click_check_out(h, title);
        steps(h, 2);
        let note = h.state().prs.note.clone();
        let (text, err) = note.expect("a note");
        assert!(err, "{text}");
        text
    };
    // unsaved edits in an editor tab: they would follow onto the other branch
    h.state_mut().tabs[0].text.push_str("// unsaved\n");
    assert_eq!(
        refused(&mut h, "#7 Fix login"),
        "Save or discard your unsaved edits first:\napp/src/main/java/com/demo/data/User.kt"
    );
    let saved = tab(&h).saved.clone();
    h.state_mut().tabs[0].text = saved;
    // a build, a test run or a preview draw of this project still running
    let ctx = h.ctx.clone();
    let sleeper = || {
        let mut c = std::process::Command::new("sleep");
        c.arg("30");
        crate::gradle::Run::spawn(c, ctx.clone()).unwrap()
    };
    h.state_mut().gradle = Some(sleeper());
    assert_eq!(
        refused(&mut h, "#7 Fix login"),
        "Wait for the Gradle build to finish"
    );
    h.state_mut().gradle = None;
    let mut plugin = super::tests_ui::Plugin::default();
    plugin.run = Some((String::new(), "a case".into(), sleeper()));
    h.state_mut().tests.plugins.push(plugin);
    assert_eq!(
        refused(&mut h, "#7 Fix login"),
        "Wait for the test run to finish"
    );
    if let Some((_, _, r)) = h.state_mut().tests.plugins[0].run.as_mut() {
        r.stop();
    }
    h.state_mut().tests.plugins.clear();
    h.state_mut().previews.busy = true;
    assert_eq!(
        refused(&mut h, "#7 Fix login"),
        "Wait for the preview draw to finish"
    );
    h.state_mut().previews.busy = false;
    h.state_mut().prs.note = None;
    // uncommitted work in a tracked file: refused, the branch stays, the file is listed
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    std::fs::write(&card, format!("{CARD_KT}// mine\n")).unwrap();
    click_check_out(&mut h, "#7 Fix login");
    wait(&mut h, "refusal", |a| {
        a.prs.note.as_ref().is_some_and(|(_, err)| *err)
    });
    let (note, _) = h.state().prs.note.clone().unwrap();
    assert_eq!(
        note,
        "Commit or stash your changes first:\napp/src/main/java/com/demo/ui/UserCard.kt"
    );
    steps(&mut h, 2);
    assert!(
        h.query_by_label(&note).is_some(),
        "the refusal is on screen"
    );
    assert_eq!(crate::git::branch(&f.root).as_deref(), Some(start.as_str()));
    assert!(tab(&h).text.contains("var age"));
    // a clean tree: gh checks out, the branch, the open file and the list follow, also while
    // the sidebar shows the Project tree (the reply is read every frame)
    git(&["checkout", "-q", "--", "."]);
    h.state_mut().prs.note = None;
    click_check_out(&mut h, "#7 Fix login");
    h.get_by_label(&format!("{}  Project", ic::TREE_STRUCTURE))
        .click();
    wait(&mut h, "checked out", checkout_done);
    assert!(!h.state().prs.shown);
    assert_eq!(
        h.state().prs.note,
        Some(("Checked out #7 (pr-7)".to_string(), false))
    );
    assert_eq!(h.state().branch.as_deref(), Some("pr-7"));
    assert_eq!(h.state().status, "Checked out #7 (pr-7)");
    wait(&mut h, "the open file reloads from disk", |a| {
        a.tabs[a.active].text.contains("val age")
    });
    h.get_by_label(&format!("{}  Pull requests", ic::GIT_PULL_REQUEST))
        .click();
    wait(&mut h, "the list reloads", |a| {
        a.prs.lists.contains_key(&crate::git::PrFilter::Mine)
    });
    steps(&mut h, 3);
    let calls = std::fs::read_to_string(bin.join("gh.log")).unwrap();
    assert_eq!(
        calls.lines().filter(|l| l.contains("--author @me")).count(),
        2,
        "the list reloads after the checkout: {calls}"
    );
    // the list asks gh for each PR's branch, which the current marker compares with
    assert!(
        calls
            .lines()
            .filter(|l| l.contains("--author @me"))
            .all(|l| l.contains("headRefName") && l.contains("headRefOid")),
        "{calls}"
    );
    assert_eq!(
        h.get_all_by_label("● current").count(),
        1,
        "the checked-out PR is marked, by its commit"
    );
    let below = |h: &Harness<'static, App>, a: &str, b: &str| {
        h.get_by_label(b).rect().center().y > h.get_by_label(a).rect().center().y
    };
    assert!(below(&h, "#7 Fix login", "● current") && below(&h, "● current", "#8 Add cards"));
    // gh fails after it made a branch: its error line, not git's progress; the branch name and
    // the Current changes lists follow anyway
    h.state_mut().git.changes = Some(Default::default());
    h.state_mut().prs.note = None;
    click_check_out(&mut h, "#8 Add cards");
    wait(&mut h, "failure", checkout_done);
    assert_eq!(
        h.state().prs.note,
        Some((
            "GraphQL: Could not resolve to a PullRequest with the number of 8.".to_string(),
            true
        ))
    );
    assert_eq!(h.state().branch.as_deref(), Some("pr-8-half"));
    wait(&mut h, "Current changes reload", |a| {
        a.git
            .changes
            .as_ref()
            .is_some_and(|c| c.branches.iter().any(|b| b == "pr-8-half"))
    });
    let _ = std::fs::remove_dir_all(&bin);
}

#[test]
fn e2e_pull_requests_of_one_project_never_show_in_another() {
    let f = Fixture::new("prswitch");
    let a_branch = crate::git::branch(&f.root);
    // project B: another repository
    let b = std::env::temp_dir().join(format!("droid-lite-e2e-prswitch-b-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&b);
    std::fs::create_dir_all(b.join("app/src/main/java/b")).unwrap();
    std::fs::write(b.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
    std::fs::write(b.join("app/src/main/java/b/B.kt"), "package b\nclass B\n").unwrap();
    let b = b.canonicalize().unwrap();
    let gb = |args: &[&str]| crate::git::run(&b, args).unwrap();
    gb(&["init", "-q", "-b", "trunk"]);
    gb(&["config", "commit.gpgsign", "false"]);
    gb(&["config", "user.name", "T"]);
    gb(&["config", "user.email", "t@example.com"]);
    gb(&["add", "."]);
    gb(&["commit", "-q", "-m", "B"]);
    // a fake gh: each project its own list; a checkout that waits and ignores SIGTERM, with a
    // child in its group
    let bin = std::env::temp_dir().join(format!("droid-lite-fake-gh-sw-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&bin);
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    std::fs::write(
        &gh,
        "#!/bin/sh\ncase \"$1 $2 $PWD\" in\n  'pr list '*prswitch-b*) echo '[{\"number\":1,\"title\":\"Only in B\"}]';;\n  'pr list '*) echo '[{\"number\":7,\"title\":\"Only in A\"}]';;\n  'pr checkout '*) trap '' TERM; sleep 30 & echo $! > \"$0.pid\"; wait; git checkout -q -b pr-7;;\nesac\n",
    )
    .unwrap();
    std::process::Command::new("chmod")
        .arg("+x")
        .arg(&gh)
        .status()
        .unwrap();
    // SAFETY: the SERIAL lock (held by the fixture) keeps other tests out of the environment.
    unsafe { std::env::set_var("DROID_LITE_GH", &gh) };
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    h.get_by_label(&format!("{}  Pull requests", ic::GIT_PULL_REQUEST))
        .click();
    wait(&mut h, "A's list", |a| {
        a.prs.lists.contains_key(&crate::git::PrFilter::Mine)
    });
    // A's checkout is still running when B opens: it is stopped (SIGTERM, then SIGKILL after
    // the grace time, as this gh ignores SIGTERM)
    click_check_out(&mut h, "#7 Only in A");
    assert!(h.state().prs.note.is_some());
    let pid_file = bin.join("gh.pid");
    // the shell creates the file before it writes the pid
    let pid = || {
        std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|t| t.trim().parse::<i32>().ok())
    };
    wait(&mut h, "gh runs", |_| pid().is_some());
    let child = pid().unwrap();
    let ctx = h.ctx.clone();
    h.state_mut().open_project(&b, &ctx);
    wait(&mut h, "B open", |a| {
        a.indexing.is_none() && a.project.as_ref().is_some_and(|p| p.root == b)
    });
    assert_eq!(h.state().branch.as_deref(), Some("trunk"));
    assert!(h.state().prs.note.is_none(), "A's checkout note is gone");
    assert!(
        h.state().prs.shown,
        "the sidebar still shows the pull requests"
    );
    assert_eq!(
        h.state().prs.stopping_count(),
        1,
        "A's checkout is being stopped"
    );
    assert!(
        !h.state().checkout_busy(),
        "nothing in B waits for A's checkout"
    );
    wait(&mut h, "B's list", |a| {
        matches!(
            a.prs.lists.get(&crate::git::PrFilter::Mine),
            Some(Ok(l)) if l.len() == 1 && l[0].number == 1
        )
    });
    steps(&mut h, 3);
    assert!(h.query_by_label("#1 Only in B").is_some());
    assert!(h.query_by_label("#7 Only in A").is_none());
    // a reply that names A's root changes nothing in B, even if it got through
    h.state_mut().checked_out(super::prs_ui::Checkout {
        root: f.root.clone(),
        number: 7,
        result: Ok(("pr-7".into(), false)),
        branch: Some("pr-7".into()),
        head: None,
    });
    assert_eq!(h.state().branch.as_deref(), Some("trunk"));
    assert!(h.state().prs.note.is_none());
    assert!(
        h.state()
            .prs
            .lists
            .contains_key(&crate::git::PrFilter::Mine)
    );
    // A's checkout ends: nothing of it reaches B, and A never switched
    wait(&mut h, "A's checkout stopped", |a| {
        a.prs.stopping_count() == 0
    });
    steps(&mut h, 5);
    assert_eq!(h.state().branch.as_deref(), Some("trunk"));
    assert!(h.state().prs.note.is_none());
    assert_eq!(crate::git::branch(&f.root), a_branch, "A did not switch");
    // SAFETY: signal 0 only checks whether the process lives (a killed child is gone once
    // launchd has reaped it)
    let gone = || unsafe { libc::kill(child, 0) } != 0;
    let until = std::time::Instant::now() + Duration::from_secs(1);
    while !gone() && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(gone(), "gh's child was killed too");
    // back in A while an old checkout of A is still being stopped: a new one waits for it
    let open = |h: &mut Harness<'static, App>, root: &Path| {
        let ctx = h.ctx.clone();
        h.state_mut().open_project(root, &ctx);
        wait(h, "project open", |a| {
            a.indexing.is_none() && a.project.as_ref().is_some_and(|p| p.root == root)
        });
    };
    let _ = std::fs::remove_file(&pid_file);
    open(&mut h, &f.root);
    wait(&mut h, "A's list", |a| {
        a.prs.lists.contains_key(&crate::git::PrFilter::Mine)
    });
    click_check_out(&mut h, "#7 Only in A");
    wait(&mut h, "gh runs", |_| pid().is_some());
    open(&mut h, &b);
    open(&mut h, &f.root);
    assert!(h.state().checkout_busy(), "A's files may still change");
    wait(&mut h, "A's list", |a| {
        a.prs.lists.contains_key(&crate::git::PrFilter::Mine)
    });
    click_check_out(&mut h, "#7 Only in A");
    steps(&mut h, 2);
    assert_eq!(
        h.state().prs.note,
        Some(("Wait for the check out of #7 to stop".to_string(), true))
    );
    // its end shows in A, the project it belongs to
    wait(&mut h, "the old checkout stopped", |a| !a.checkout_busy());
    assert_eq!(
        h.state().prs.note,
        Some(("Check out of #7 was stopped".to_string(), true))
    );
    assert_eq!(crate::git::branch(&f.root), a_branch);
    drop(h);
    let _ = std::fs::remove_dir_all(&bin);
    let _ = std::fs::remove_dir_all(&b);
}

#[test]
fn e2e_autosave_never_overwrites_a_file_changed_on_disk() {
    let f = Fixture::new("autosavedisk");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    assert!(h.state().settings.autosave);
    watcher_live(&mut h, &user);
    type_text(&mut h, "mine");
    std::fs::write(&user, "package com.demo.data\n\nclass Theirs\n").unwrap();
    wait(&mut h, "conflict bar", |a| a.tabs[a.active].disk_changed);
    // the window loses focus: the other version stays on disk, the edits stay in the editor
    h.input_mut().focused = true;
    steps(&mut h, 2);
    h.input_mut().focused = false;
    steps(&mut h, 3);
    let theirs = "package com.demo.data\n\nclass Theirs\n";
    assert_eq!(std::fs::read_to_string(&user).unwrap(), theirs);
    assert!(tab(&h).dirty() && tab(&h).text.contains("mine"));
    assert!(tab(&h).disk_changed, "the bar still asks");
    // nor on quit; the edits go to local history instead, so a forced quit loses nothing
    eframe::App::on_exit(h.state_mut());
    assert_eq!(std::fs::read_to_string(&user).unwrap(), theirs);
    let kept = super::comfort::history(&user);
    assert_eq!(
        kept.first()
            .map(|v| std::fs::read_to_string(&v.file).unwrap()),
        Some(tab(&h).text.clone()),
        "the unsaved edits are in local history"
    );
    // Keep mine: from then on auto-save writes the edits
    h.input_mut().focused = true;
    steps(&mut h, 2);
    h.get_by_label("Keep mine").click();
    steps(&mut h, 2);
    h.input_mut().focused = false;
    steps(&mut h, 3);
    h.state_mut().wait_saves();
    assert!(std::fs::read_to_string(&user).unwrap().contains("mine"));
}

/// Puts the keyboard focus in the active editor, as a click in it does.
fn focus_editor(h: &mut Harness<'static, App>) {
    let id = egui::Id::unique(("editor", &tab(h).path));
    h.ctx.memory_mut(|m| m.request_focus(id));
    steps(h, 2);
    assert!(
        h.ctx.memory(|m| m.has_focus(id)),
        "the editor has the focus"
    );
}

/// Asks the window to close, as its close button does; whether the app cancelled it.
fn ask_to_close(h: &mut Harness<'static, App>) -> bool {
    h.input_mut()
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    h.step();
    h.output()
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .is_some_and(|v| {
            v.commands
                .iter()
                .any(|c| matches!(c, egui::ViewportCommand::CancelClose))
        })
}

#[test]
fn e2e_closing_with_edits_auto_save_will_not_write_asks_first() {
    let f = Fixture::new("closeask");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &user);
    watcher_live(&mut h, &user);
    type_text(&mut h, "mine");
    assert!(tab(&h).dirty());
    // edits auto-save writes: the window waits for that save without blocking, then closes
    assert!(ask_to_close(&mut h), "the close waits for the save");
    wait(&mut h, "closed once saved", |a| a.close_ok);
    assert!(std::fs::read_to_string(&user).unwrap().contains("mine"));
    // (a test window stays open) typing goes on
    h.state_mut().close_ok = false;
    type_text(&mut h, "more");
    assert!(tab(&h).dirty());
    // the file changed on disk meanwhile: the close waits for a choice
    let theirs = "package com.demo.data\n\nclass Theirs\n";
    std::fs::write(&user, theirs).unwrap();
    wait(&mut h, "conflict bar", |a| a.tabs[a.active].disk_changed);
    assert!(ask_to_close(&mut h), "the close is cancelled");
    steps(&mut h, 2);
    let list =
        "These files have edits that are not saved:\napp/src/main/java/com/demo/data/User.kt";
    assert!(h.query_by_label(list).is_some(), "the files are listed");
    h.get_by_label("Cancel").click();
    steps(&mut h, 3);
    assert!(h.query_by_label(list).is_none());
    assert!(!h.state().close_ok);
    assert_eq!(std::fs::read_to_string(&user).unwrap(), theirs);
    // Keep a copy and close: the edits go to local history, the file on disk stays
    assert!(ask_to_close(&mut h));
    steps(&mut h, 2);
    h.get_by_label("Keep a copy and close").click();
    steps(&mut h, 3);
    assert!(h.state().close_ok && !h.state().close_asked);
    let newest = |p: &Path| {
        super::comfort::history(p)
            .first()
            .map(|v| std::fs::read_to_string(&v.file).unwrap())
    };
    assert_eq!(newest(&user), Some(tab(&h).text.clone()));
    assert_eq!(std::fs::read_to_string(&user).unwrap(), theirs);
    assert!(!ask_to_close(&mut h), "then the close goes through");
    // Keep my version (save): written, then closed
    h.state_mut().close_ok = false;
    assert!(ask_to_close(&mut h));
    steps(&mut h, 2);
    h.get_by_label("Keep my version (save)").click();
    steps(&mut h, 3);
    h.state_mut().wait_saves();
    steps(&mut h, 2); // closes once written
    assert!(std::fs::read_to_string(&user).unwrap().contains("mine"));
    assert!(h.state().close_ok && !h.state().close_asked);
    // a file deleted on disk while it has edits asks too
    h.state_mut().close_ok = false;
    open(&mut h, &card);
    watcher_live(&mut h, &card);
    type_text(&mut h, "x");
    std::fs::remove_file(&card).unwrap();
    wait(&mut h, "deleted", |a| a.tabs[a.active].deleted);
    assert!(ask_to_close(&mut h));
    steps(&mut h, 2);
    assert!(
        h.query_by_label(
            "These files have edits that are not saved:\napp/src/main/java/com/demo/ui/UserCard.kt"
        )
        .is_some()
    );
    // auto-save off: every edit counts
    h.get_by_label("Keep a copy and close").click();
    steps(&mut h, 3);
    assert_eq!(newest(&card), Some(tab(&h).text.clone()));
    h.state_mut().close_ok = false;
    h.state_mut().settings.autosave = false;
    let active = h.state().active;
    h.state_mut().close_tab(active); // a deleted file's tab closes even with edits
    assert_eq!(tab(&h).path, user);
    let a = h.state().active;
    h.state_mut().tabs[a].text.push_str("// y\n");
    assert!(ask_to_close(&mut h), "with auto-save off, any edit asks");
}

/// The newest local history version of `path`.
fn newest_version(path: &Path) -> Option<String> {
    super::comfort::history(path)
        .first()
        .map(|v| std::fs::read_to_string(&v.file).unwrap())
}

/// A folder dropped on the window.
#[derive(Debug)]
struct DroppedFolder(PathBuf);

impl egui::DroppedFile for DroppedFolder {
    fn path(&self) -> &Path {
        &self.0
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        Err("a folder".into())
    }
}

#[test]
fn e2e_switching_project_with_unsaved_edits_asks_first() {
    let f = Fixture::new("switchask");
    // project B: another folder
    let b = std::env::temp_dir().join(format!("droid-lite-e2e-switch-b-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&b);
    std::fs::create_dir_all(b.join("app/src/main/java/b")).unwrap();
    std::fs::write(b.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
    std::fs::write(b.join("app/src/main/java/b/B.kt"), "package b\nclass B\n").unwrap();
    let b = b.canonicalize().unwrap();
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    let switch = |h: &mut Harness<'static, App>, root: &Path| {
        let ctx = h.ctx.clone();
        h.state_mut().open_project(root, &ctx);
        steps(h, 2);
    };
    let opened = |h: &mut Harness<'static, App>, root: &Path| {
        wait(h, "project open", |a| {
            a.indexing.is_none() && a.project.as_ref().is_some_and(|p| p.root == root)
        });
    };
    let edit = |h: &mut Harness<'static, App>, s: &str| {
        open(h, &user);
        let a = h.state().active;
        h.state_mut().tabs[a].text.push_str(s);
    };
    // edits auto-save writes: written, then the switch goes through at once
    edit(&mut h, "// one\n");
    switch(&mut h, &b);
    opened(&mut h, &b);
    assert!(
        std::fs::read_to_string(&user)
            .unwrap()
            .ends_with("// one\n")
    );
    switch(&mut h, &f.root);
    opened(&mut h, &f.root);
    // the file changed on disk meanwhile: a folder dropped on the window waits for a choice
    edit(&mut h, "// two\n");
    watcher_live(&mut h, &user);
    let theirs = "package com.demo.data\n\nclass Theirs\n";
    std::fs::write(&user, theirs).unwrap();
    wait(&mut h, "conflict bar", |a| a.tabs[a.active].disk_changed);
    let typed = tab(&h).text.clone();
    let drop_b = |h: &mut Harness<'static, App>| {
        let folder = std::sync::Arc::new(DroppedFolder(b.clone()));
        h.input_mut().dropped_files.push(folder);
        steps(h, 3);
    };
    drop_b(&mut h);
    let list =
        "These files have edits that are not saved:\napp/src/main/java/com/demo/data/User.kt";
    assert!(h.query_by_label(list).is_some(), "the files are listed");
    assert_eq!(h.state().project.as_ref().unwrap().root, f.root);
    // Cancel: the project, the tab and its edits stay; the file on disk is not touched
    h.get_by_label("Cancel").click();
    steps(&mut h, 3);
    assert!(h.query_by_label(list).is_none());
    assert!(h.state().switch_to.is_none());
    assert_eq!(h.state().project.as_ref().unwrap().root, f.root);
    assert_eq!(tab(&h).text, typed);
    assert_eq!(std::fs::read_to_string(&user).unwrap(), theirs);
    // Keep a copy and switch: the edits go to local history, the file on disk stays
    drop_b(&mut h);
    h.get_by_label("Keep a copy and switch").click();
    opened(&mut h, &b);
    assert_eq!(newest_version(&user), Some(typed));
    assert_eq!(std::fs::read_to_string(&user).unwrap(), theirs);
    // auto-save off: Save writes the edits, then the switch goes on
    switch(&mut h, &f.root);
    opened(&mut h, &f.root);
    h.state_mut().settings.autosave = false;
    edit(&mut h, "// three\n");
    switch(&mut h, &b);
    assert!(
        h.query_by_label(list).is_some(),
        "with auto-save off, any edit asks"
    );
    h.get_by_label("Save").click();
    opened(&mut h, &b);
    assert_eq!(
        std::fs::read_to_string(&user).unwrap(),
        format!("{theirs}// three\n")
    );
    // a switch that does not ask (as the dialog's own) still keeps unsaved edits in local history
    switch(&mut h, &f.root);
    opened(&mut h, &f.root);
    edit(&mut h, "// four\n");
    let typed = tab(&h).text.clone();
    let ctx = h.ctx.clone();
    h.state_mut().switch_project(&b, &ctx);
    opened(&mut h, &b);
    assert_eq!(newest_version(&user), Some(typed));
    let _ = std::fs::remove_dir_all(&b);
}

#[test]
fn e2e_a_running_check_out_locks_edits_and_commands_and_quit_stops_it() {
    let f = Fixture::new("cobusy");
    let git = |args: &[&str]| crate::git::run(&f.root, args).unwrap();
    let start = crate::git::branch(&f.root).unwrap();
    // a fake gh: checking out #7 waits for gh.go, then switches to a branch without UserCard.kt
    let bin = std::env::temp_dir().join(format!("droid-lite-fake-gh-busy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&bin);
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    std::fs::write(
        &gh,
        "#!/bin/sh\ncase \"$1 $2 $3\" in\n  'pr list '*) echo '[{\"number\":7,\"title\":\"Fix login\"}]';;\n  'pr checkout 7') echo $$ > \"$0.pid\"; while [ ! -f \"$0.go\" ]; do sleep 0.05; done; git checkout -q -b pr-7 && git rm -q app/src/main/java/com/demo/ui/UserCard.kt && git commit -qm rm;;\n  *) exit 2;;\nesac\n",
    )
    .unwrap();
    std::process::Command::new("chmod")
        .arg("+x")
        .arg(&gh)
        .status()
        .unwrap();
    // SAFETY: the SERIAL lock (held by the fixture) keeps other tests out of the environment.
    unsafe { std::env::set_var("DROID_LITE_GH", &gh) };
    let (pid_file, go) = (bin.join("gh.pid"), bin.join("gh.go"));
    let mut h = f.harness();
    open_panels(&mut h); // the old start: all three panels open
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &user);
    watcher_live(&mut h, &user);
    h.get_by_label(&format!("{}  Pull requests", ic::GIT_PULL_REQUEST))
        .click();
    wait(&mut h, "the PR list", |a| {
        a.prs.lists.contains_key(&crate::git::PrFilter::Mine)
    });
    click_check_out(&mut h, "#7 Fix login");
    // the shell makes the file before `echo` writes the pid: wait for the number
    wait(&mut h, "gh runs", |_| std::fs::read_to_string(&pid_file).is_ok_and(|s| s.trim().parse::<i32>().is_ok()));
    assert!(h.state().checkout_busy());
    let wait_note = super::prs_ui::WAIT_CHECKOUT;
    // typing changes nothing: plain text, nor a bracket pair
    let before = tab(&h).text.clone();
    place_cursor(&mut h, "emptyList()", 11); // a line end, where ( gets its )
    focus_editor(&mut h);
    type_text(&mut h, "z");
    type_text(&mut h, "(");
    assert_eq!(tab(&h).text, before);
    // nor do line commands
    let ctx = h.ctx.clone();
    h.state_mut().run(Action::DuplicateLine, &ctx);
    assert_eq!(tab(&h).text, before);
    assert_eq!(h.state().status, wait_note);
    // an edit made before is neither auto-saved when the window loses focus nor saved
    let a = h.state().active;
    h.state_mut().tabs[a].text.push_str("// later\n");
    h.input_mut().focused = true;
    steps(&mut h, 2);
    h.input_mut().focused = false;
    steps(&mut h, 3);
    assert_eq!(std::fs::read_to_string(&user).unwrap(), USER_KT);
    h.state_mut().status.clear();
    h.state_mut().save();
    h.state_mut().wait_saves();
    assert_eq!(h.state().status, wait_note);
    assert_eq!(std::fs::read_to_string(&user).unwrap(), USER_KT);
    h.state_mut().tabs[a].text = before.clone();
    // builds, test runs and Git commands wait
    h.state_mut().status.clear();
    h.state_mut().run_gradle("assembleDebug".into(), &ctx);
    assert!(h.state().gradle.is_none());
    assert_eq!(h.state().status, wait_note);
    h.state_mut().tests.plugins.push(Default::default());
    h.state_mut().status.clear();
    h.state_mut().run_case(0, "a case", None, &ctx);
    assert_eq!(h.state().status, wait_note);
    h.state_mut().tests.plugins.clear();
    let head = crate::git::head_sha(&f.root);
    h.state_mut().status.clear();
    h.state_mut()
        .git_command(&["commit", "-q", "--allow-empty", "-m", "during"]);
    assert_eq!(h.state().status, wait_note);
    assert_eq!(crate::git::head_sha(&f.root), head);
    // a change bar's revert, a completion, a run on a device and a Current changes revert wait too
    h.state_mut().status.clear();
    let hunk = crate::git::Hunk {
        new_start: 0,
        new_len: 1,
        old: vec!["package other".into()],
    };
    h.state_mut().revert_hunk(&hunk);
    assert_eq!(
        (tab(&h).text.clone(), h.state().status.as_str()),
        (before.clone(), wait_note)
    );
    h.state_mut().status.clear();
    let path = tab(&h).path.clone();
    h.state_mut().completion = Some(Completion {
        path,
        start: 0,
        items: vec![Item {
            label: "zzz".into(),
            detail: String::new(),
            insert: "zzz".into(),
            import: None,
            template: None,
        }],
        own: Vec::new(),
        typed: String::new(),
        selected: 0,
        asked: true,
    });
    h.state_mut().accept_completion();
    assert_eq!(
        (tab(&h).text.clone(), h.state().status.as_str()),
        (before.clone(), wait_note)
    );
    h.state_mut().status.clear();
    h.state_mut()
        .run_on_device(crate::device::Launch::App, &ctx);
    assert_eq!(h.state().status, wait_note, "not: no device");
    h.state_mut().status.clear();
    std::fs::write(&card, format!("{CARD_KT}// mine\n")).unwrap();
    let root = f.root.clone();
    h.state_mut().revert_file(
        &root,
        super::git_ui::Revert::Working {
            path: card.clone(),
            untracked: false,
        },
    );
    assert_eq!(h.state().status, wait_note);
    assert!(
        std::fs::read_to_string(&card)
            .unwrap()
            .ends_with("// mine\n")
    );
    std::fs::write(&card, CARD_KT).unwrap();
    // a file with previews opened now is not drawn
    open(&mut h, &card);
    steps(&mut h, 5);
    assert!(h.state().previews.sent.is_none() && !h.state().previews.busy);
    // the checkout ends: the deleted file's clean tab closes, editing works again
    std::fs::write(&go, "").unwrap();
    wait(&mut h, "checked out", |a| !a.checkout_busy());
    assert_eq!(
        h.state().prs.note,
        Some(("Checked out #7 (pr-7)".to_string(), false))
    );
    assert!(
        h.state().tabs.iter().all(|t| t.path != card),
        "no ⌘S writes it back"
    );
    assert_eq!(tab(&h).path, user);
    focus_editor(&mut h);
    type_text(&mut h, "z");
    assert_ne!(tab(&h).text, before);
    h.state_mut().tabs[a].text = before.clone();
    // HEAD moves outside Droid Lite: "● current" follows with the next refresh
    assert_eq!(h.state().prs.head, crate::git::head_sha(&f.root));
    git(&["commit", "-q", "--allow-empty", "-m", "outside"]);
    h.state_mut().git.changes_stale = true;
    let moved = crate::git::head_sha(&f.root);
    wait(&mut h, "HEAD refreshed", |a| a.prs.head == moved);
    // quit during a checkout: gh stops first; edits go to local history, not over the files
    git(&["checkout", "-q", &start]);
    let _ = std::fs::remove_file(&go);
    let _ = std::fs::remove_file(&pid_file);
    wait(&mut h, "the PR list", |a| {
        a.prs.lists.contains_key(&crate::git::PrFilter::Mine)
    });
    h.state_mut().prs.note = None;
    click_check_out(&mut h, "#7 Fix login");
    // the shell makes the file before `echo` writes the pid: wait for the number
    wait(&mut h, "gh runs", |_| std::fs::read_to_string(&pid_file).is_ok_and(|s| s.trim().parse::<i32>().is_ok()));
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    h.state_mut().tabs[a].text.push_str("// quit\n");
    eframe::App::on_exit(h.state_mut());
    // SAFETY: signal 0 only checks whether the process lives
    assert!(unsafe { libc::kill(pid, 0) } != 0, "gh was stopped");
    assert!(!h.state().checkout_busy());
    assert_eq!(std::fs::read_to_string(&user).unwrap(), USER_KT);
    let kept = super::comfort::history(&user);
    assert_eq!(
        kept.first()
            .map(|v| std::fs::read_to_string(&v.file).unwrap()),
        Some(tab(&h).text.clone())
    );
    drop(h);
    let _ = std::fs::remove_dir_all(&bin);
}

fn set_mode(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Another small project next to the fixture, for project switches.
fn other_project(name: &str) -> PathBuf {
    let b = std::env::temp_dir().join(format!("droid-lite-e2e-{name}-b-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&b);
    std::fs::create_dir_all(b.join("app/src/main/java/b")).unwrap();
    std::fs::write(b.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
    std::fs::write(b.join("app/src/main/java/b/B.kt"), "package b\nclass B\n").unwrap();
    b.canonicalize().unwrap()
}

/// The text of each backup in the unsaved folder of fixture `f`.
fn unsaved_backups(f: &Fixture) -> Vec<String> {
    std::fs::read_dir(f.config.join("unsaved"))
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let v: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(e.ok()?.path()).ok()?).ok()?;
            Some(v["text"].as_str()?.to_string())
        })
        .collect()
}

#[test]
fn e2e_a_copy_that_cannot_be_kept_keeps_the_window_and_the_project_open() {
    let f = Fixture::new("copyfail");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    h.state_mut().settings.autosave = false;
    let a = h.state().active;
    h.state_mut().tabs[a].text.push_str("// typed\n");
    let typed = tab(&h).text.clone();
    // local history cannot be written
    let history = f.config.join("history");
    std::fs::create_dir_all(&history).unwrap();
    set_mode(&history, 0o555);
    let why = format!("Could not keep a copy of {}: ", user.display());
    // Keep a copy and close: the window stays open and says why
    assert!(ask_to_close(&mut h));
    steps(&mut h, 2);
    h.get_by_label("Keep a copy and close").click();
    steps(&mut h, 3);
    assert!(
        !h.state().close_ok && h.state().close_asked,
        "the window stays open"
    );
    assert!(h.state().status.starts_with(&why), "{}", h.state().status);
    assert!(
        h.state()
            .copy_error
            .as_deref()
            .is_some_and(|e| e.starts_with(&why))
    );
    assert!(
        h.query_all_by_label_contains(&why).count() >= 2,
        "the window says why too"
    );
    h.get_by_label("Cancel").click();
    steps(&mut h, 2);
    assert!(h.state().copy_error.is_none());
    // Keep a copy and switch: this project stays open
    let b = other_project("copyfail");
    let ctx = h.ctx.clone();
    h.state_mut().open_project(&b, &ctx);
    steps(&mut h, 2);
    h.get_by_label("Keep a copy and switch").click();
    steps(&mut h, 3);
    assert_eq!(
        h.state().project.as_ref().map(|p| p.root.clone()),
        Some(f.root.clone())
    );
    assert!(h.state().indexing.is_none() && h.state().switch_to.is_some());
    assert_eq!(tab(&h).text, typed);
    assert!(h.state().status.starts_with(&why), "{}", h.state().status);
    h.get_by_label("Cancel").click();
    steps(&mut h, 2);
    // Revert and closing the tab keep the edits as well
    h.state_mut().revert();
    assert_eq!(tab(&h).text, typed);
    let a = h.state().active;
    h.state_mut().tabs[a].deleted = true;
    h.state_mut().close_tab(a);
    assert_eq!(tab(&h).text, typed, "the tab stays open");
    h.state_mut().tabs[a].deleted = false;
    // a forced quit: the edits go to the unsaved folder instead
    eframe::App::on_exit(h.state_mut());
    assert_eq!(unsaved_backups(&f), vec![typed.clone()]);
    set_mode(&history, 0o755);
    // the next start puts them back in their tab
    drop(h);
    let mut h = f.harness();
    wait(&mut h, "recovered", |a| {
        a.toast_texts()
            .contains(&"Recovered unsaved edits for User.kt")
    });
    let t = h.state().tabs.iter().find(|t| t.path == user).unwrap();
    assert_eq!(t.text, typed);
    assert!(t.dirty(), "recovered edits are not saved yet");
    assert_eq!(
        std::fs::read_to_string(&user).unwrap(),
        USER_KT,
        "the file is not touched"
    );
    let _ = std::fs::remove_dir_all(&b);
}

#[test]
fn e2e_save_never_overwrites_another_version_it_could_not_keep() {
    let f = Fixture::new("savecopyfail");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    h.state_mut().settings.autosave = false;
    let history = f.config.join("history");
    std::fs::create_dir_all(&history).unwrap();
    set_mode(&history, 0o555);
    // the disk has what was loaded: no copy is needed, the save goes on
    let a = h.state().active;
    h.state_mut().tabs[a].text.push_str("// one\n");
    h.state_mut().save();
    h.state_mut().wait_saves();
    assert!(
        std::fs::read_to_string(&user)
            .unwrap()
            .ends_with("// one\n")
    );
    // another version on disk that cannot be kept: not overwritten
    h.state_mut().tabs[a].text.push_str("// two\n");
    let theirs = "package com.demo.data\n\nclass Theirs\n";
    std::fs::write(&user, theirs).unwrap();
    h.state_mut().save();
    h.state_mut().wait_saves();
    assert_eq!(std::fs::read_to_string(&user).unwrap(), theirs);
    assert!(
        h.state()
            .status
            .starts_with(&format!("Could not keep a copy of {}", user.display())),
        "{}",
        h.state().status
    );
    assert!(tab(&h).dirty());
    set_mode(&history, 0o755);
    h.state_mut().save();
    h.state_mut().wait_saves();
    assert!(
        std::fs::read_to_string(&user)
            .unwrap()
            .ends_with("// two\n")
    );
    assert_eq!(newest_version(&user).as_deref(), Some(theirs));
}

#[test]
fn e2e_save_of_a_clean_tab_never_overwrites_a_change_on_disk() {
    let f = Fixture::new("savecleanchanged");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    // changed on disk; the watcher has not told the tab yet (nor will it here)
    h.state_mut().watcher = None;
    let theirs = "package com.demo.data\n\nclass Theirs\n";
    std::fs::write(&user, theirs).unwrap();
    h.state_mut().save();
    h.state_mut().wait_saves();
    assert_eq!(std::fs::read_to_string(&user).unwrap(), theirs);
    assert_eq!(
        h.state().status,
        "File changed on disk; reload or keep yours"
    );
    assert!(tab(&h).disk_changed);
    // Keep mine: then ⌘S writes it, and the other version is in local history
    steps(&mut h, 2);
    h.get_by_label("Keep mine").click();
    steps(&mut h, 2);
    h.state_mut().save();
    h.state_mut().wait_saves();
    assert_eq!(std::fs::read_to_string(&user).unwrap(), USER_KT);
    assert_eq!(newest_version(&user).as_deref(), Some(theirs));
}

#[test]
fn e2e_a_file_that_cannot_be_read_never_blanks_its_tab() {
    let f = Fixture::new("unreadable");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    watcher_live(&mut h, &user);
    std::fs::write(&user, [0xff, 0xfe, b'x']).unwrap();
    wait(&mut h, "unreadable", |a| {
        a.tabs[a.active].unreadable.is_some()
    });
    assert_eq!(tab(&h).text, USER_KT, "the tab keeps its text");
    assert!(tab(&h).disk_changed);
    steps(&mut h, 2);
    h.get_by_label_contains("cannot be read as text now (it is not UTF-8 text)");
    // ⌘S does not write over it unasked
    h.state_mut().save();
    h.state_mut().wait_saves();
    assert_eq!(std::fs::read(&user).unwrap(), [0xff, 0xfe, b'x']);
    // a version in local history that is not UTF-8 is not restored: it says why
    super::comfort::record_text(&user, &[0xff, 0xfe]).unwrap();
    h.state_mut().history_for = Some(user.clone());
    steps(&mut h, 2);
    h.get_all_by_label("Restore").next().unwrap().click();
    steps(&mut h, 2);
    assert!(
        h.state().status.contains("is not UTF-8 text"),
        "{}",
        h.state().status
    );
    assert_eq!(tab(&h).text, USER_KT);
}

#[test]
fn e2e_disk_changes_apply_in_the_order_they_happened() {
    let f = Fixture::new("diskorder");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    let (tx1, rx1) = channel();
    let (tx2, rx2) = channel();
    h.state_mut().disk_rx.extend([rx1, rx2]);
    let change = |t: &str| vec![super::disk::DiskChange::File(user.clone(), t.into(), None)];
    // the newer batch is read first: it waits for the older one
    tx2.send(change("// newer\n")).unwrap();
    steps(&mut h, 2);
    assert_eq!(tab(&h).text, USER_KT);
    tx1.send(change("// older\n")).unwrap();
    steps(&mut h, 2);
    assert_eq!(tab(&h).text, "// newer\n");
    assert!(h.state().disk_rx.is_empty());
}

#[test]
fn e2e_own_late_save_event_is_not_a_change_on_disk() {
    let f = Fixture::new("latesave");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    let a = h.state().active;
    h.state_mut().tabs[a].text.push_str("// one\n");
    h.state_mut().save();
    h.state_mut().wait_saves();
    let saved = tab(&h).text.clone();
    h.state_mut().tabs[a].text.push_str("// two\n");
    // the watcher reports that save after more typing
    let (tx, rx) = channel();
    h.state_mut().disk_rx.push(rx);
    tx.send(vec![super::disk::DiskChange::File(
        user.clone(),
        saved,
        None,
    )])
    .unwrap();
    steps(&mut h, 2);
    assert!(!tab(&h).disk_changed, "no changed-on-disk bar");
    assert!(tab(&h).text.ends_with("// two\n"));
    // ⌘S does not write over a change on disk until Keep mine is chosen
    h.state_mut().tabs[a].disk_changed = true;
    h.state_mut().save();
    h.state_mut().wait_saves();
    assert!(tab(&h).disk_changed && tab(&h).dirty(), "the bar still asks");
    // Keep mine; then a successful save clears the deleted bar too
    h.state_mut().tabs[a].disk_changed = false;
    h.state_mut().tabs[a].deleted = true;
    h.state_mut().save();
    h.state_mut().wait_saves();
    assert!(!tab(&h).disk_changed && !tab(&h).deleted);
}

#[test]
fn e2e_a_late_watcher_event_for_a_save_keeps_the_typed_symbols_in_the_index() {
    let f = Fixture::new("latesaveindex");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    let a = h.state().active;
    h.state_mut().save();
    h.state_mut().wait_saves();
    let saved = tab(&h).text.clone();
    h.state_mut().tabs[a].text.push_str("class Typed\n");
    h.state_mut().tabs[a].mark_edited();
    h.state_mut().settle(true);
    let has_typed = |h: &Harness<'static, App>| {
        let app = h.state();
        app.index.settle();
        let index = app.index.read();
        index.files[user.as_path()]
            .decls
            .iter()
            .any(|d| d.name == "Typed")
    };
    assert!(has_typed(&h), "the index has the typed class");
    // the watcher reports the earlier save now
    let (tx, rx) = channel();
    h.state_mut().disk_rx.push(rx);
    let syms = crate::kotlin::scan_file(&user, &saved);
    tx.send(vec![super::disk::DiskChange::File(
        user.clone(),
        saved,
        Some(syms),
    )])
    .unwrap();
    wait(&mut h, "the event applied", |a| a.disk_rx.is_empty());
    assert!(has_typed(&h), "still there after the event");
}

#[test]
fn e2e_a_stuck_save_never_freezes_the_window_and_a_revert_runs_once_it_lands() {
    let f = Fixture::new("stucksave");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    // the save thread hangs (a stuck network disk) with a save of User.kt behind it
    let (unstick, stuck) = channel::<()>();
    saver::run(move || {
        let _ = stuck.recv_timeout(Duration::from_secs(30));
    });
    let a = h.state().active;
    h.state_mut().tabs[a].text.push_str("// typed\n");
    h.state_mut().save_tab(false);
    h.state_mut().tabs[a].text.push_str("// more\n");
    h.state_mut().revert();
    assert!(
        h.state()
            .status
            .starts_with("Revert User.kt runs when the save on its way is done"),
        "{}",
        h.state().status
    );
    assert!(tab(&h).text.ends_with("// more\n"), "not reverted yet");
    unstick.send(()).unwrap();
    h.state_mut().wait_saves();
    let disk = std::fs::read_to_string(&user).unwrap();
    assert!(disk.ends_with("// typed\n"));
    assert_eq!(tab(&h).text, disk, "reverted to what was saved");
}

#[test]
fn e2e_an_action_waiting_for_a_save_does_not_run_after_more_typing() {
    let f = Fixture::new("stucksave-typed");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    let (unstick, stuck) = channel::<()>();
    saver::run(move || {
        let _ = stuck.recv_timeout(Duration::from_secs(30));
    });
    let a = h.state().active;
    h.state_mut().tabs[a].text.push_str("// typed\n");
    h.state_mut().save_tab(false);
    h.state_mut().revert();
    h.state_mut().tabs[a]
        .text
        .push_str("// typed after the revert\n");
    h.state_mut().tabs[a].mark_edited();
    unstick.send(()).unwrap();
    h.state_mut().wait_saves();
    assert!(
        tab(&h).text.ends_with("// typed after the revert\n"),
        "not reverted"
    );
    assert!(
        h.state()
            .status
            .starts_with("Revert User.kt did not run: User.kt changed meanwhile"),
        "{}",
        h.state().status
    );
}

/// Hangs the save thread (a stuck network disk) until the returned sender sends or is dropped
/// (a test that fails first lets it go as it unwinds).
fn stuck_disk() -> std::sync::mpsc::Sender<()> {
    let (unstick, stuck) = channel::<()>();
    saver::run(move || {
        let _ = stuck.recv_timeout(Duration::from_secs(30));
    });
    unstick
}

/// Opens User.kt, types at its end and saves it behind a stuck disk: (User.kt, the sender that
/// lets the disk go).
fn save_on_a_stuck_disk(
    f: &Fixture,
    h: &mut Harness<'static, App>,
) -> (PathBuf, std::sync::mpsc::Sender<()>) {
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(h, &user);
    let unstick = stuck_disk();
    let a = h.state_mut();
    a.settings.autosave = false;
    let i = a.active;
    a.tabs[i].text.push_str("// typed\n");
    a.tabs[i].mark_edited();
    a.save_tab(false);
    (user, unstick)
}

/// An action that counts its runs.
fn counted(n: &std::rc::Rc<std::cell::Cell<u32>>) -> impl FnOnce(&mut App) + 'static {
    let n = n.clone();
    move |_| n.set(n.get() + 1)
}

#[test]
fn e2e_an_action_asked_for_twice_while_a_save_is_on_its_way_runs_once() {
    let f = Fixture::new("after-saves-twice");
    let mut h = f.harness();
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let runs = std::rc::Rc::new(std::cell::Cell::new(0));
    let a = h.state_mut();
    assert!(!a.settle_saves("git stash", counted(&runs)));
    assert!(!a.settle_saves("git stash", counted(&runs)));
    unstick.send(()).unwrap();
    a.wait_saves();
    assert_eq!(runs.get(), 1);
}

#[test]
fn e2e_actions_waiting_for_a_save_are_dropped_when_another_project_opens() {
    let f = Fixture::new("after-saves-switch");
    let mut h = f.harness();
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let runs = std::rc::Rc::new(std::cell::Cell::new(0));
    h.state_mut().settle_saves("git stash", counted(&runs));
    let (other, ctx) = (f.path("app"), h.ctx.clone());
    h.state_mut().switch_project(&other, &ctx);
    assert!(h.state().after_saves.is_empty());
    unstick.send(()).unwrap();
    h.state_mut().wait_saves();
    assert_eq!(runs.get(), 0);
}

#[test]
fn e2e_a_checkout_that_waited_for_a_save_drops_the_actions_queued_after_it() {
    let f = Fixture::new("after-saves-checkout");
    let mut h = f.harness();
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let runs = std::rc::Rc::new(std::cell::Cell::new(0));
    let a = h.state_mut();
    a.git_command(&["checkout", "-q", "-b", "other"]);
    a.settle_saves("Rename A → B", counted(&runs));
    unstick.send(()).unwrap();
    a.wait_saves();
    assert_eq!(a.branch.as_deref(), Some("other"), "the checkout ran");
    assert_eq!(runs.get(), 0, "asked for on the old branch");
}

#[test]
fn e2e_a_git_action_waiting_for_a_save_is_dropped_when_head_moved_meanwhile() {
    let f = Fixture::new("after-saves-head");
    let mut h = f.harness();
    let (user, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let root = f.root.clone();
    h.state_mut().revert_file(
        &root,
        git_ui::Revert::Working {
            path: user.clone(),
            untracked: false,
        },
    );
    // the state it was asked in is read before the commit below
    h.state_mut().wait_asked();
    // a commit made outside Droid Lite while the disk is stuck
    let made = std::process::Command::new("git")
        .args(["commit", "-q", "--allow-empty", "-m", "elsewhere"])
        .current_dir(&root)
        .status()
        .unwrap();
    assert!(made.success());
    unstick.send(()).unwrap();
    h.state_mut().wait_saves();
    assert!(
        std::fs::read_to_string(&user)
            .unwrap()
            .ends_with("// typed\n"),
        "not reverted"
    );
    assert!(
        h.state().status.starts_with(
            "Git revert User.kt did not run: the branch or the staged files changed meanwhile"
        ),
        "{}",
        h.state().status
    );
}

#[test]
fn e2e_an_action_waiting_for_a_save_shows_and_can_be_cancelled() {
    let f = Fixture::new("after-saves-cancel");
    let mut h = f.harness();
    let (user, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let i = h.state().active;
    h.state_mut().tabs[i].text.push_str("// more\n");
    h.state_mut().tabs[i].mark_edited();
    h.state_mut().revert();
    steps(&mut h, 2);
    assert!(
        h.query_by_label("Waiting for save: Revert User.kt")
            .is_some()
    );
    h.get_by_label("Cancel Revert User.kt").click();
    steps(&mut h, 2);
    assert!(
        h.query_by_label("Waiting for save: Revert User.kt")
            .is_none()
    );
    unstick.send(()).unwrap();
    h.state_mut().wait_saves();
    assert!(tab(&h).text.ends_with("// more\n"), "not reverted");
    assert!(
        std::fs::read_to_string(&user)
            .unwrap()
            .ends_with("// typed\n")
    );
}

#[test]
fn e2e_an_edit_undone_while_an_action_waits_for_a_save_still_counts_as_a_change() {
    let f = Fixture::new("after-saves-revs");
    let mut h = f.harness();
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let runs = std::rc::Rc::new(std::cell::Cell::new(0));
    let a = h.state_mut();
    a.settle_saves("git stash", counted(&runs));
    let i = a.active;
    // typed and typed away again: the same text, a newer version
    a.tabs[i].text.push('x');
    a.tabs[i].mark_edited();
    a.tabs[i].text.pop();
    a.tabs[i].mark_edited();
    unstick.send(()).unwrap();
    a.wait_saves();
    assert_eq!(runs.get(), 0);
    assert!(
        a.status.contains("User.kt changed meanwhile"),
        "{}",
        a.status
    );
}

/// The repository state ([`App::stamp`]) a test holds back: its root, how many more are
/// worked out for it before that one, whether it is read before or after the hold, "held" and
/// "go on".
#[allow(clippy::type_complexity)]
static HELD: Mutex<Option<(PathBuf, usize, bool, std::sync::mpsc::Sender<()>, Receiver<()>)>> =
    Mutex::new(None);

/// [`crate::git::state_stamp`], except the one [`hold_stamp`] holds back until the test's go.
fn held_stamp(root: &Path) -> Option<String> {
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    let due = match held.as_mut() {
        Some((r, n, ..)) if r.as_path() == root => {
            *n -= 1;
            *n == 0
        }
        _ => false,
    };
    let gate = if due { held.take() } else { None };
    drop(held);
    let Some((_, _, read_first, held, go)) = gate else {
        return crate::git::state_stamp(root);
    };
    let s = read_first.then(|| crate::git::state_stamp(root));
    let _ = held.send(());
    let _ = go.recv_timeout(Duration::from_secs(30));
    s.unwrap_or_else(|| crate::git::state_stamp(root))
}

/// Holds back the `nth` (from 1) repository state the app works out from now on, read from git
/// before the hold when `read_first`, else after it: (it is held, go on).
fn hold_stamp(
    a: &mut App,
    nth: usize,
    read_first: bool,
) -> (Receiver<()>, std::sync::mpsc::Sender<()>) {
    let root = a.project.as_ref().unwrap().root.clone();
    let (held_tx, held) = channel();
    let (go, go_rx) = channel();
    *HELD.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((root, nth, read_first, held_tx, go_rx));
    a.stamp = held_stamp;
    (held, go)
}

/// What git prints in `root`.
fn git_out(root: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Lets the stuck save land and applies it, without running anything that waits on a git state.
fn land_saves(a: &mut App) {
    while a.saves_pending > 0 {
        saver::wait();
        a.poll_saves();
    }
}

#[test]
fn e2e_git_add_then_commit_queued_behind_a_save_both_run() {
    let f = Fixture::new("after-saves-add-commit");
    let mut h = f.harness();
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let a = h.state_mut();
    a.git_command(&["add", "app/src/main/java/com/demo/data/User.kt"]);
    a.git_command(&["commit", "-q", "-m", "typed"]);
    assert_eq!(a.after_saves.len(), 2);
    unstick.send(()).unwrap();
    a.wait_saves();
    assert_eq!(git_out(&f.root, &["log", "-1", "--format=%s"]), "typed\n", "{}", a.status);
    assert!(
        git_out(&f.root, &["show", "--name-only", "--format=", "HEAD"]).contains("User.kt"),
        "the commit has the file the add staged"
    );
}

#[test]
fn e2e_an_action_asked_for_again_keeps_its_place_before_the_ones_behind_it() {
    let f = Fixture::new("after-saves-again");
    let mut h = f.harness();
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let a = h.state_mut();
    a.git_command(&["add", "app/src/main/java/com/demo/data/User.kt"]);
    a.git_command(&["commit", "-q", "-m", "typed"]);
    // the add clicked again while both wait
    a.git_command(&["add", "app/src/main/java/com/demo/data/User.kt"]);
    let order: Vec<&str> = a.after_saves.iter().map(|w| w.what.as_str()).collect();
    assert_eq!(order.len(), 2, "{order:?}");
    assert!(order[0].starts_with("git add"), "{order:?}");
    unstick.send(()).unwrap();
    a.wait_saves();
    assert_eq!(git_out(&f.root, &["log", "-1", "--format=%s"]), "typed\n", "{}", a.status);
    assert!(
        git_out(&f.root, &["show", "--name-only", "--format=", "HEAD"]).contains("User.kt"),
        "the add ran before the commit"
    );
}

#[test]
fn e2e_actions_on_same_named_files_or_of_two_kinds_wait_side_by_side() {
    let f = Fixture::new("after-saves-same-name");
    let other = f.path("app/src/main/java/com/demo/other/User.kt");
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::write(&other, "package com.demo.other\n").unwrap();
    let mut h = f.harness();
    let (user, unstick) = save_on_a_stuck_disk(&f, &mut h);
    open(&mut h, &other);
    let a = h.state_mut();
    let o = a.active;
    a.tabs[o].text.push_str("// typed\n");
    a.tabs[o].mark_edited();
    let u = a.tabs.iter().position(|t| t.path == user).unwrap();
    a.active = u;
    a.revert();
    a.active = o;
    a.revert();
    a.close_tab(u);
    let keys: Vec<&str> = a.after_saves.iter().map(|w| w.key.as_str()).collect();
    assert_eq!(keys.len(), 3, "{keys:?}");
    unstick.send(()).unwrap();
    a.wait_saves();
    assert!(a.tabs.iter().all(|t| t.path != user), "closed: {}", a.status);
    let t = a.tabs.iter().find(|t| t.path == other).unwrap();
    assert_eq!(t.text, "package com.demo.other\n", "reverted");
}

#[test]
fn e2e_a_git_action_waiting_for_a_save_is_dropped_when_files_were_staged_meanwhile() {
    let f = Fixture::new("after-saves-staged");
    let mut h = f.harness();
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    std::fs::write(f.path("notes.txt"), "notes\n").unwrap();
    let a = h.state_mut();
    a.git_command(&["commit", "-q", "--allow-empty", "-m", "mine"]);
    a.wait_asked();
    // staged outside Droid Lite while the disk is stuck
    git_out(&f.root, &["add", "notes.txt"]);
    unstick.send(()).unwrap();
    a.wait_saves();
    assert_ne!(git_out(&f.root, &["log", "-1", "--format=%s"]), "mine\n");
    assert!(
        a.status.starts_with(
            "git commit -q --allow-empty -m mine did not run: the branch or the staged files changed meanwhile"
        ),
        "{}",
        a.status
    );
}

#[test]
fn e2e_an_action_asked_for_while_others_wait_runs_after_them() {
    let f = Fixture::new("after-saves-order");
    let mut h = f.harness();
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    std::fs::write(f.path("notes.txt"), "notes\n").unwrap();
    let a = h.state_mut();
    // the commit's state when it is to run: read, then held back
    let (read, go) = hold_stamp(a, 2, true);
    a.git_command(&["commit", "-q", "--allow-empty", "-m", "first"]);
    a.wait_asked();
    unstick.send(()).unwrap();
    land_saves(a);
    read.recv_timeout(Duration::from_secs(30)).unwrap();
    // no save on its way, the commit still waits: a new click waits behind it
    a.git_command(&["add", "notes.txt"]);
    assert_eq!(a.after_saves.len(), 2, "{}", a.status);
    assert_eq!(git_out(&f.root, &["diff", "--cached", "--name-only"]), "");
    go.send(()).unwrap();
    a.wait_saves();
    assert_eq!(git_out(&f.root, &["log", "-1", "--format=%s"]), "first\n", "{}", a.status);
    assert!(!git_out(&f.root, &["show", "--name-only", "--format=", "HEAD"]).contains("notes"));
    assert_eq!(
        git_out(&f.root, &["diff", "--cached", "--name-only"]),
        "notes.txt\n",
        "the add ran after"
    );
}

#[test]
fn e2e_a_git_state_worked_out_while_git_ran_is_worked_out_again() {
    let f = Fixture::new("after-saves-moved");
    let mut h = f.harness();
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    std::fs::write(f.path("notes.txt"), "notes\n").unwrap();
    let a = h.state_mut();
    let (read, go) = hold_stamp(a, 2, true);
    a.git_command(&["commit", "-q", "--allow-empty", "-m", "first"]);
    a.wait_asked();
    unstick.send(()).unwrap();
    land_saves(a);
    read.recv_timeout(Duration::from_secs(30)).unwrap();
    // git run by this app after that state was read
    crate::git::run(&f.root, &["add", "notes.txt"]).unwrap();
    go.send(()).unwrap();
    a.wait_saves();
    assert_ne!(git_out(&f.root, &["log", "-1", "--format=%s"]), "first\n");
    assert!(
        a.status.ends_with("did not run: the branch or the staged files changed meanwhile"),
        "{}",
        a.status
    );
}

#[test]
fn e2e_a_git_action_whose_asked_state_was_read_while_git_ran_is_dropped() {
    let f = Fixture::new("after-saves-asked-moved");
    let mut h = f.harness();
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    std::fs::write(f.path("notes.txt"), "notes\n").unwrap();
    let a = h.state_mut();
    // the commit's state when asked: read only after the add below
    let (held, go) = hold_stamp(a, 1, false);
    a.git_command(&["commit", "-q", "-m", "first"]);
    held.recv_timeout(Duration::from_secs(30)).unwrap();
    crate::git::run(&f.root, &["add", "notes.txt"]).unwrap();
    go.send(()).unwrap();
    unstick.send(()).unwrap();
    a.wait_saves();
    assert_ne!(git_out(&f.root, &["log", "-1", "--format=%s"]), "first\n");
    assert!(a.status.ends_with("did not run: git ran meanwhile"), "{}", a.status);
}

#[test]
fn e2e_an_action_ahead_of_a_git_action_runs_while_the_git_state_is_worked_out() {
    let f = Fixture::new("after-saves-ahead");
    let mut h = f.harness();
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let runs = std::rc::Rc::new(std::cell::Cell::new(0));
    let a = h.state_mut();
    // the commit's state when asked: read, then held back
    let (read, go) = hold_stamp(a, 1, true);
    a.settle_saves("Rename A → B", counted(&runs));
    a.git_command(&["commit", "-q", "--allow-empty", "-m", "first"]);
    read.recv_timeout(Duration::from_secs(30)).unwrap();
    unstick.send(()).unwrap();
    land_saves(a);
    assert_eq!(runs.get(), 1, "{}", a.status);
    assert_eq!(a.after_saves.len(), 1, "the commit waits");
    go.send(()).unwrap();
    a.wait_saves();
    assert_eq!(git_out(&f.root, &["log", "-1", "--format=%s"]), "first\n", "{}", a.status);
}

#[test]
fn e2e_an_action_behind_one_that_changed_a_text_still_runs() {
    let f = Fixture::new("after-saves-revert-then");
    let mut h = f.harness();
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let runs = std::rc::Rc::new(std::cell::Cell::new(0));
    let a = h.state_mut();
    let i = a.active;
    a.tabs[i].text.push_str("// more\n");
    a.tabs[i].mark_edited();
    a.revert();
    a.settle_saves("git stash", counted(&runs));
    unstick.send(()).unwrap();
    a.wait_saves();
    assert!(!a.tabs[i].text.ends_with("// more\n"), "reverted");
    assert_eq!(runs.get(), 1, "{}", a.status);
}

#[test]
fn e2e_every_action_dropped_in_a_round_stays_in_the_notices() {
    let f = Fixture::new("after-saves-notices");
    let mut h = f.harness();
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let runs = std::rc::Rc::new(std::cell::Cell::new(0));
    let a = h.state_mut();
    a.settle_saves("Rename A → B", counted(&runs));
    a.settle_saves("Rename C → D", counted(&runs));
    let i = a.active;
    a.tabs[i].text.push_str("// more\n");
    a.tabs[i].mark_edited();
    unstick.send(()).unwrap();
    a.wait_saves();
    assert_eq!(runs.get(), 0);
    let notices: Vec<&str> = a.notices.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        notices,
        [
            "Rename A → B did not run: User.kt changed meanwhile",
            "Rename C → D did not run: User.kt changed meanwhile"
        ]
    );
}

#[test]
fn e2e_six_actions_dropped_in_one_round_show_one_older_until_dismissed() {
    let f = Fixture::new("after-saves-six");
    let mut h = f.harness();
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let runs = std::rc::Rc::new(std::cell::Cell::new(0));
    let a = h.state_mut();
    for k in 0..6 {
        a.settle_saves(&format!("Rename A{k} → B{k}"), counted(&runs));
    }
    let i = a.active;
    a.tabs[i].text.push_str("// more\n");
    a.tabs[i].mark_edited();
    unstick.send(()).unwrap();
    a.wait_saves();
    assert_eq!(runs.get(), 0);
    assert_eq!(a.notices.len(), 5);
    assert!(a.notices[0].0.starts_with("Rename A1 → B1 did not run"));
    steps(&mut h, 2);
    assert!(h.query_by_label("+1 older").is_some());
    h.get_by_label("Dismiss").click();
    steps(&mut h, 2);
    assert!(h.state().notices.is_empty());
    assert!(h.query_by_label("+1 older").is_none());
}

#[test]
fn e2e_opening_or_closing_other_tabs_keeps_an_action_waiting_for_a_save() {
    let f = Fixture::new("after-saves-tabs");
    let mut h = f.harness();
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &card);
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let runs = std::rc::Rc::new(std::cell::Cell::new(0));
    h.state_mut().settle_saves("git stash", counted(&runs));
    // a clean tab closed and another file opened while it waits
    let c = h.state().tabs.iter().position(|t| t.path == card).unwrap();
    h.state_mut().close_tab(c);
    open(&mut h, &f.path("app/build.gradle.kts"));
    unstick.send(()).unwrap();
    h.state_mut().wait_saves();
    assert_eq!(runs.get(), 1, "{}", h.state().status);
}

#[test]
fn e2e_a_notice_seen_again_is_counted_and_only_the_last_ones_stay() {
    let f = Fixture::new("after-saves-notice-cap");
    let mut h = f.harness();
    for i in 0..7 {
        h.state_mut().notice(format!("Rename {i} did not run"));
    }
    h.state_mut().notice("Rename 6 did not run".into());
    let kept: Vec<(&str, u32)> = h
        .state()
        .notices
        .iter()
        .map(|(n, k)| (n.as_str(), *k))
        .collect();
    assert_eq!(
        kept,
        [
            ("Rename 2 did not run", 1),
            ("Rename 3 did not run", 1),
            ("Rename 4 did not run", 1),
            ("Rename 5 did not run", 1),
            ("Rename 6 did not run", 2)
        ]
    );
    steps(&mut h, 2);
    assert!(h.query_by_label("Rename 6 did not run (×2)").is_some());
    assert!(h.query_by_label("Rename 1 did not run").is_none());
    assert!(h.query_by_label("+2 older").is_some());
}

#[test]
fn e2e_waiting_actions_are_told_apart_by_their_place() {
    let f = Fixture::new("after-saves-keys");
    let mut h = f.harness();
    let (user, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    let a = h.state_mut();
    a.ask_rename("name", "title", std::slice::from_ref(&user));
    a.ask_rename("name", "title", std::slice::from_ref(&card));
    a.git_command(&["status"]);
    a.write_translation("app_name".into(), 0, "Demo");
    let keys: Vec<String> = a.after_saves.iter().map(|w| w.key.clone()).collect();
    assert_eq!(keys.len(), 4, "{keys:?}");
    let root = f.root.display().to_string();
    assert!(keys[2].ends_with(&root), "{}", keys[2]);
    assert!(keys[3].ends_with(&root), "{}", keys[3]);
    unstick.send(()).unwrap();
    a.wait_saves();
}

#[test]
fn e2e_a_pr_check_out_is_refused_until_the_actions_waiting_for_a_save_ran() {
    let f = Fixture::new("after-saves-pr");
    let mut h = f.harness();
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let a = h.state_mut();
    let (read, go) = hold_stamp(a, 1, true);
    a.git_command(&["commit", "-q", "--allow-empty", "-m", "first"]);
    read.recv_timeout(Duration::from_secs(30)).unwrap();
    unstick.send(()).unwrap();
    land_saves(a);
    assert_eq!(
        a.checkout_refusal(&f.root).as_deref(),
        Some("Wait for the actions waiting for a save to finish")
    );
    go.send(()).unwrap();
    a.wait_saves();
    assert_eq!(a.checkout_refusal(&f.root), None);
}

#[test]
fn e2e_a_close_waits_for_a_stuck_save_and_a_second_close_quits_now() {
    let f = Fixture::new("close-stuck");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    let (unstick, stuck) = channel::<()>();
    saver::run(move || {
        let _ = stuck.recv_timeout(Duration::from_secs(30));
    });
    let a = h.state().active;
    h.state_mut().tabs[a].text.push_str("// typed\n");
    assert!(
        ask_to_close(&mut h),
        "the close waits for auto-save's write"
    );
    assert!(!h.state().close_ok && !h.state().quit_now);
    assert!(
        h.state().status.starts_with("Closing when"),
        "{}",
        h.state().status
    );
    assert!(!ask_to_close(&mut h), "asked again: it closes now");
    assert!(h.state().close_ok && h.state().quit_now);
    unstick.send(()).unwrap();
    h.state_mut().wait_saves();
}

#[test]
fn e2e_undo_of_a_rename_never_overwrites_a_new_file_at_the_old_name() {
    let f = Fixture::new("undorename");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    let person = f.path("app/src/main/java/com/demo/data/Person.kt");
    std::fs::write(&person, "class Person\n").unwrap();
    // User.kt was made again after the rename to Person.kt
    h.state_mut().undo = Some(refactor_ui::Undo::of(&user, &person, Vec::new()));
    h.state_mut().undo_refactor();
    assert!(
        h.state().status.contains("exists again"),
        "{}",
        h.state().status
    );
    assert_eq!(std::fs::read_to_string(&user).unwrap(), USER_KT);
    assert_eq!(std::fs::read_to_string(&person).unwrap(), "class Person\n");
    assert!(h.state().undo.is_some(), "the undo can run later");
    // a file it cannot write back is reported, not "Undid"
    std::fs::remove_file(&user).unwrap();
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    set_mode(&card, 0o444);
    let files = vec![(card.clone(), "x".into())];
    h.state_mut().undo = Some(refactor_ui::Undo::of(&user, &person, files));
    h.state_mut().undo_refactor();
    set_mode(&card, 0o644);
    assert!(user.exists() && !person.exists());
    assert!(
        h.state()
            .status
            .starts_with("Undid rename test only in part: Cannot write"),
        "{}",
        h.state().status
    );
    assert_eq!(std::fs::read_to_string(&card).unwrap(), CARD_KT);
}

#[test]
fn e2e_unsaved_edits_are_backed_up_and_recovered_after_a_crash() {
    let f = Fixture::new("crashbackup");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    h.state_mut().settings.autosave = false;
    assert!(unsaved_backups(&f).is_empty(), "nothing without edits");
    let a = h.state().active;
    h.state_mut().tabs[a].text.push_str("// one\n");
    h.state_mut().tabs[a].mark_edited();
    steps(&mut h, 2);
    let one = tab(&h).text.clone();
    assert_eq!(unsaved_backups(&f), vec![one.clone()]);
    // more typing is written at most every 30 s
    h.state_mut().tabs[a].text.push_str("// two\n");
    h.state_mut().tabs[a].mark_edited();
    steps(&mut h, 2);
    assert_eq!(unsaved_backups(&f), vec![one.clone()]);
    h.state_mut().backup.written_at = None; // 30 s later
    steps(&mut h, 2);
    let two = tab(&h).text.clone();
    assert_eq!(unsaved_backups(&f), vec![two.clone()]);
    // the app ends without on_exit (a crash): the next start puts the edits back
    drop(h);
    let mut h = f.harness();
    wait(&mut h, "recovered", |a| {
        a.toast_texts()
            .contains(&"Recovered unsaved edits for User.kt")
    });
    assert_eq!(
        h.state().tabs.iter().find(|t| t.path == user).unwrap().text,
        two
    );
    // once saved, the backup goes
    let i = h.state().tabs.iter().position(|t| t.path == user).unwrap();
    h.state_mut().active = i;
    h.state_mut().save();
    h.state_mut().wait_saves();
    h.state_mut().backup.written_at = None;
    steps(&mut h, 2);
    assert!(unsaved_backups(&f).is_empty());
}

#[test]
fn e2e_a_backup_older_than_the_file_on_disk_is_offered_with_a_diff_not_put_back() {
    let f = Fixture::new("stalebackup");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    h.state_mut().settings.autosave = false;
    let a = h.state().active;
    h.state_mut().tabs[a]
        .text
        .push_str("// typed before the crash\n");
    h.state_mut().tabs[a].mark_edited();
    steps(&mut h, 2);
    let typed = tab(&h).text.clone();
    assert_eq!(unsaved_backups(&f), vec![typed.clone()]);
    // a crash, then the file is saved from another editor
    drop(h);
    let theirs = "package com.demo.data\n\nclass Theirs\n";
    std::fs::write(&user, theirs).unwrap();
    let mut h = f.harness();
    wait(&mut h, "offered", |a| {
        a.toast_texts()
            .iter()
            .any(|t| t.starts_with("Changed on disk since their unsaved backup"))
    });
    assert!(
        h.state()
            .tabs
            .iter()
            .filter(|t| t.path == user)
            .all(|t| t.text == theirs)
    );
    assert_eq!(
        std::fs::read_to_string(&user).unwrap(),
        theirs,
        "the newer file stays"
    );
    assert_eq!(
        newest_version(&user).as_deref(),
        Some(typed.as_str()),
        "the backup is in Local history"
    );
    let (title, diff) = h.state().git.commit.clone().expect("a diff is shown");
    assert!(title.contains("Unsaved backup of User.kt"), "{title}");
    assert!(
        diff.iter().any(|l| l == "+// typed before the crash"),
        "{diff:?}"
    );
    assert!(unsaved_backups(&f).is_empty(), "not offered again");
}

#[test]
fn e2e_another_running_window_keeps_its_backups() {
    let f = Fixture::new("otherwindow");
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    let dir = f.config.join("unsaved");
    let typed = format!("{USER_KT}// typed in the other window\n");
    // a backup the other window (a live process) wrote
    let file = super::backup::write_one(&dir, &user, &typed).unwrap();
    let mut other = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let mut v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    v["pid"] = other.id().into();
    v["start"] = super::backup::started(other.id()).unwrap().into();
    let theirs = dir.join(format!("other-{}.json", other.id()));
    std::fs::write(&theirs, v.to_string()).unwrap();
    std::fs::remove_file(&file).unwrap();
    let mut h = f.harness();
    steps(&mut h, 3);
    assert!(
        h.state()
            .tabs
            .iter()
            .filter(|t| t.path == user)
            .all(|t| t.text == USER_KT)
    );
    assert!(theirs.exists(), "the other window's backup stays");
    assert!(
        !h.state()
            .toast_texts()
            .iter()
            .any(|t| t.contains("Recovered"))
    );
    // that window crashed: the next start takes it
    other.kill().unwrap();
    other.wait().unwrap();
    drop(h);
    let mut h = f.harness();
    wait(&mut h, "recovered", |a| {
        a.toast_texts()
            .contains(&"Recovered unsaved edits for User.kt")
    });
    assert_eq!(
        h.state().tabs.iter().find(|t| t.path == user).unwrap().text,
        typed
    );
    assert!(!theirs.exists(), "this window's own backup replaces it");
    assert_eq!(unsaved_backups(&f), vec![typed]);
}

#[test]
fn e2e_a_panic_time_backup_goes_once_its_tab_is_saved() {
    let f = Fixture::new("panicbackup");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    h.state_mut().settings.autosave = false;
    // the folder was written a moment ago: the next write waits 30 s
    h.state_mut().backup.written_at = Some(std::time::Instant::now());
    let a = h.state().active;
    h.state_mut().tabs[a].text.push_str("// typed\n");
    h.state_mut().tabs[a].mark_edited();
    steps(&mut h, 2);
    assert!(unsaved_backups(&f).is_empty());
    // a panic on a worker thread writes the snapshot; the window goes on
    assert_eq!(super::backup::write_snapshot(true), 1);
    assert_eq!(unsaved_backups(&f).len(), 1);
    h.state_mut().save();
    h.state_mut().wait_saves();
    steps(&mut h, 2);
    assert!(unsaved_backups(&f).is_empty(), "saved: the backup goes");
}

#[test]
fn e2e_autosave_never_writes_over_a_change_on_disk_the_watcher_has_not_reported() {
    let f = Fixture::new("autosaverace");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    h.state_mut().watcher = None;
    let a = h.state().active;
    h.state_mut().tabs[a].text.push_str("// mine\n");
    h.state_mut().tabs[a].mark_edited();
    let theirs = "package com.demo.data\n\nclass Theirs\n";
    std::fs::write(&user, theirs).unwrap();
    h.state_mut().autosave();
    h.state_mut().wait_saves();
    assert_eq!(std::fs::read_to_string(&user).unwrap(), theirs);
    assert!(tab(&h).disk_changed && tab(&h).dirty(), "the bar asks");
    assert!(
        h.state().status.starts_with("Auto-save did not write"),
        "{}",
        h.state().status
    );
    // Keep mine: auto-save writes it
    steps(&mut h, 2);
    h.get_by_label("Keep mine").click();
    steps(&mut h, 2);
    h.state_mut().autosave();
    h.state_mut().wait_saves();
    assert!(
        std::fs::read_to_string(&user)
            .unwrap()
            .ends_with("// mine\n")
    );
    // deleted meanwhile: auto-save does not bring it back
    std::fs::remove_file(&user).unwrap();
    h.state_mut().tabs[a].text.push_str("// more\n");
    h.state_mut().autosave();
    h.state_mut().wait_saves();
    assert!(!user.exists());
    assert!(tab(&h).deleted);
}

#[test]
fn e2e_translations_and_history_restore_wait_for_a_checkout() {
    let f = Fixture::new("checkoutlock");
    let strings = |dir: &str, text: &str| {
        let p = f.path(&format!("app/src/main/res/{dir}/strings.xml"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let xml = format!("<resources>\n    <string name=\"hi\">{text}</string>\n</resources>\n");
        std::fs::write(&p, xml).unwrap();
        p
    };
    strings("values", "Hi");
    let hindi = strings("values-hi", "Namaste");
    let mut h = f.harness();
    wait(&mut h, "resources", |a| {
        a.res.get("string", "hi").len() == 2
    });
    let ctx = h.ctx.clone();
    h.state_mut().run(Action::Translations, &ctx);
    steps(&mut h, 3);
    let root = f.root.clone();
    let _reply = h.state_mut().prs.add_stopping(&root, 7);
    assert!(h.state().checkout_busy());
    // the columns are the sorted folders: values, values-hi
    h.state_mut().write_translation("hi".into(), 1, "Alvida");
    assert_eq!(h.state().status, super::prs_ui::WAIT_CHECKOUT);
    assert!(std::fs::read_to_string(&hindi).unwrap().contains("Namaste"));
    // local history Restore waits too
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    super::comfort::record_text(&user, b"old").unwrap();
    open(&mut h, &user);
    h.state_mut().translations.open = false;
    h.state_mut().history_for = Some(user.clone());
    steps(&mut h, 2);
    h.get_all_by_label("Restore").next().unwrap().click();
    steps(&mut h, 2);
    assert_eq!(h.state().status, super::prs_ui::WAIT_CHECKOUT);
    assert_eq!(tab(&h).text, USER_KT);
}

#[test]
fn e2e_a_stopped_checkout_reply_waits_while_the_project_opens() {
    let f = Fixture::new("heldreply");
    let mut h = f.harness();
    let root = f.root.clone();
    let reply = h.state_mut().prs.add_stopping(&root, 7);
    // the project is opening again when the stop is confirmed
    let project = h.state_mut().project.take();
    let (_opening, rx) = channel();
    h.state_mut().indexing = Some(rx);
    reply
        .send(super::prs_ui::Checkout {
            root: root.clone(),
            number: 7,
            result: Err("Check out of #7 was stopped".into()),
            branch: crate::git::branch(&root),
            head: None,
        })
        .unwrap();
    steps(&mut h, 2);
    assert_eq!(h.state().prs.stopping_count(), 1, "the reply waits");
    h.state_mut().project = project;
    h.state_mut().indexing = None;
    assert!(h.state().checkout_busy(), "busy until the stop shows");
    steps(&mut h, 2);
    assert!(!h.state().checkout_busy());
    assert_eq!(
        h.state().prs.note,
        Some(("Check out of #7 was stopped".to_string(), true))
    );
}

/// The editor's text area on screen.
fn editor_rect(h: &Harness<'static, App>) -> egui::Rect {
    h.get_by_role(egui::accesskit::Role::MultilineTextInput)
        .rect()
}

/// The Diff checkbox is greyed out.
fn diff_disabled(h: &Harness<'static, App>) -> bool {
    use egui_kittest::kittest::NodeT;
    h.get_by_label("Diff").accesskit_node().is_disabled()
}

fn diff_view(a: &App) -> Option<std::sync::Arc<super::diff_view::Aligned>> {
    a.tabs[a.active].diff.view.clone()
}

/// The one changed word of a changed row, on the old and the new side.
fn words(r: &super::diff_view::Row) -> ((usize, usize), (usize, usize)) {
    let one = |v: &[std::ops::Range<usize>]| {
        assert_eq!(v.len(), 1, "{v:?}");
        (v[0].start, v[0].end)
    };
    (one(&r.old_words), one(&r.new_words))
}

/// (added, removed, changed) of the active tab's diff.
fn diff_counts(a: &App) -> Option<(usize, usize, usize)> {
    diff_view(a).map(|v| (v.added, v.removed, v.changed))
}

#[test]
fn e2e_diff_checkbox_splits_the_tab_and_follows_typing() {
    use super::diff_view::Kind;
    let f = Fixture::new("diffview");
    let mut h = f.harness();
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    open(&mut h, &card);
    wait(&mut h, "git status", |a| {
        a.git.changes.as_ref().is_some_and(|c| c.repo)
    });
    // line 7 changed ("count" → "clicks"), line 13 (`@Preview`) removed
    {
        let t = h.state_mut().tabs.last_mut().unwrap();
        t.text = CARD_KT
            .replace(
                "val count = mutableStateOf(0)",
                "val clicks = mutableStateOf(0)",
            )
            .replace("@Preview\n", "");
        t.reanalyse(); // shorter text: the symbols must follow before the Compose panel reads them
    }
    steps(&mut h, 2);
    let alone = editor_rect(&h);
    assert!(!diff_disabled(&h));
    assert!(
        h.query_by_label("Last commit").is_none(),
        "off: the normal editor"
    );
    h.get_by_label("Diff").click();
    wait(&mut h, "diff", |a| diff_counts(a) == Some((0, 1, 1)));
    steps(&mut h, 3);
    let v = diff_view(h.state()).unwrap();
    let changed = &v.rows[v.row_of_new[6]];
    assert_eq!(changed.kind, Kind::Changed);
    assert_eq!(words(changed), ((8, 13), (8, 14)));
    // the removed line is a spacer row above the editor's line 13
    assert_eq!(v.room, [(12, 1)]);
    // two columns: the older version on the left half, the editor on the right half
    let left = tab(&h).diff.left.expect("left column");
    let split = editor_rect(&h);
    assert!(split.left() > left.right(), "{split:?} {left:?}");
    // each column about half of the editor (the rail and the side panels leave it ~700 pt at 1440)
    assert!(
        left.width() > alone.width() * 0.4 && split.left() > alone.left() + alone.width() * 0.4,
        "{left:?} {alone:?}"
    );
    h.get_by_label("Last commit");
    h.get_by_label_contains("0 added · 1 removed · 1 changed");
    // the editor rows below the removed line moved down one row, so both sides stay aligned
    let font = egui::FontId::monospace(crate::theme::font_size());
    let row_h = h.ctx.fonts_mut(|f| f.row_height(&font));
    let gap = |h: &Harness<'static, App>| {
        let c = tab(h).cache.as_ref().unwrap();
        let g = c
            .shown
            .as_ref()
            .map_or(c.galley.clone(), |(_, g)| g.clone());
        g.rows[12].pos.y - g.rows[11].pos.y
    };
    let gap_on = gap(&h);
    if let Ok(dir) = std::env::var("DROID_LITE_SNAPSHOT_DIR") {
        h.render()
            .unwrap()
            .save(Path::new(&dir).join("e2e-diff.png"))
            .unwrap();
    }
    // typing updates the highlight: a new last line is added
    let end = tab(&h).text.len();
    h.state_mut().tabs.last_mut().unwrap().goto = Some(end);
    steps(&mut h, 3);
    type_text(&mut h, "// note");
    assert!(tab(&h).text.ends_with("}\n// note"));
    wait(&mut h, "added line", |a| diff_counts(a) == Some((1, 1, 1)));
    let v = diff_view(h.state()).unwrap();
    assert_eq!(v.rows.last().unwrap().kind, Kind::Added);
    // remembered in the session
    let session = std::fs::read_dir(f.config.join("sessions"))
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .collect::<String>();
    assert!(session.contains(r#""diff":"head""#), "{session}");
    // a running checkout makes the editor read-only, also with the diff on
    let root = f.root.clone();
    let reply = h.state_mut().prs.add_stopping(&root, 7);
    type_text(&mut h, "zzz");
    assert!(
        tab(&h).text.ends_with("}\n// note"),
        "no edit during a checkout"
    );
    drop(reply);
    h.state_mut().prs = Default::default();
    // off again (the shortcut): the normal editor
    key(&mut h, Modifiers::CTRL | Modifiers::SHIFT, Key::D);
    steps(&mut h, 2);
    assert!(!tab(&h).diff.on);
    assert!(tab(&h).diff.left.is_none());
    assert!((editor_rect(&h).left() - alone.left()).abs() < 1.0);
    assert!(h.query_by_label("Last commit").is_none());
    // the spacer row is gone
    let gap_off = gap(&h);
    assert!(
        (gap_on - gap_off - row_h).abs() < 0.5,
        "{gap_on} {gap_off} {row_h}"
    );
}

#[test]
fn e2e_diff_session_restores_the_checkbox() {
    let f = Fixture::new("diffsession");
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    {
        let mut h = f.harness();
        open(&mut h, &card);
        wait(&mut h, "git status", |a| {
            a.git.changes.as_ref().is_some_and(|c| c.repo)
        });
        h.get_by_label("Diff").click();
        steps(&mut h, 2);
        h.get_by_label("PR base").click();
        steps(&mut h, 2);
        assert_eq!(tab(&h).diff.against, super::diff_view::Against::Base);
    }
    let h = f.harness();
    let t = &h.state().tabs[h.state().active];
    assert_eq!(t.path, card);
    assert!(t.diff.on);
    assert_eq!(t.diff.against, super::diff_view::Against::Base);
}

#[test]
fn e2e_diff_compares_with_the_pr_base() {
    let f = Fixture::new("diffbase");
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&f.root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let main = git(&["branch", "--show-current"]);
    git(&["update-ref", &format!("refs/remotes/origin/{main}"), &main]);
    git(&["checkout", "-q", "-b", "feature"]);
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    std::fs::write(&user, USER_KT.replace("var age", "val age")).unwrap();
    git(&["commit", "-q", "-am", "feature"]);
    let mut h = f.harness();
    open(&mut h, &user);
    wait(&mut h, "PR base", |a| {
        a.git
            .changes
            .as_ref()
            .is_some_and(|c| c.repo && c.base.is_some())
    });
    h.get_by_label("Diff").click();
    // committed: nothing changed since the last commit
    wait(&mut h, "vs HEAD", |a| diff_counts(a) == Some((0, 0, 0)));
    steps(&mut h, 2);
    h.get_by_label("No changes");
    h.get_by_label("PR base").click();
    wait(&mut h, "vs the PR base", |a| {
        diff_counts(a) == Some((0, 0, 1))
    });
    steps(&mut h, 2);
    h.get_by_label_contains("0 added · 0 removed · 1 changed");
    let v = diff_view(h.state()).unwrap();
    let r = &v.rows[2];
    assert_eq!(words(r), ((34, 37), (34, 37)));
    assert_eq!(
        v.old_lines[2],
        "data class User(val name: String, var age: Int)"
    );
    // back to the last commit
    h.get_by_label("Last commit").click();
    wait(&mut h, "vs HEAD again", |a| {
        diff_counts(a) == Some((0, 0, 0))
    });
}

#[test]
fn e2e_diff_is_disabled_outside_git() {
    let f = Fixture::new("diffnogit");
    std::fs::remove_dir_all(f.root.join(".git")).unwrap();
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/data/User.kt"));
    wait(&mut h, "git status", |a| a.git.changes.is_some());
    steps(&mut h, 2);
    assert!(!h.state().git.changes.as_ref().unwrap().repo);
    assert!(diff_disabled(&h));
    h.get_by_label("Diff").click();
    steps(&mut h, 2);
    key(&mut h, Modifiers::CTRL | Modifiers::SHIFT, Key::D);
    assert!(!tab(&h).diff.on);
    assert!(tab(&h).diff.left.is_none());
    assert!(
        h.state().status.starts_with("Not a git project"),
        "{}",
        h.state().status
    );
}

/// UI-thread cost of the diff: the editor part of a frame on a 5,000-line file, diff off and on.
/// `cargo test --release e2e_diff_frame_cost -- --nocapture` prints the numbers.
#[test]
fn e2e_diff_frame_cost_on_a_5000_line_file() {
    let f = Fixture::new("diffperf");
    let big = f.path("app/src/main/java/com/demo/Big.kt");
    let text: String = (0..5000)
        .map(|i| format!("    val value{i} = compute({i}, \"label {i}\") // line {i}\n"))
        .collect();
    std::fs::write(&big, &text).unwrap();
    for args in [&["add", "."][..], &["commit", "-q", "-m", "big"]] {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&f.root)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    let mut h = f.harness();
    open(&mut h, &big);
    wait(&mut h, "git status", |a| {
        a.git.changes.as_ref().is_some_and(|c| c.repo)
    });
    // every 10th line changed, every 50th removed
    let edited: String = text
        .lines()
        .enumerate()
        .filter(|(i, _)| i % 50 != 25)
        .map(|(i, l)| {
            if i % 10 == 3 {
                format!("{}\n", l.replace("compute", "computeAgain"))
            } else {
                format!("{l}\n")
            }
        })
        .collect();
    {
        let t = h.state_mut().tabs.last_mut().unwrap();
        t.text = edited;
        t.reanalyse();
    }
    // the middle of the file, where rows of every kind are on screen; typing makes line 2502
    // (unchanged) a changed one
    let mid = tab(&h).text.find("value2502 ").unwrap();
    h.state_mut().tabs.last_mut().unwrap().goto = Some(mid);
    steps(&mut h, 5);
    let editor_ms = |h: &mut Harness<'static, App>| {
        let mut v: Vec<f32> = (0..40)
            .map(|_| {
                h.step();
                let a = h.state();
                a.perf
                    .last
                    .iter()
                    .find(|(s, _)| *s == "editor")
                    .map_or(0.0, |s| s.1)
            })
            .collect();
        v.sort_by(f32::total_cmp);
        v[v.len() / 2]
    };
    // the slowest editor part of the frames while typing ten characters (and the compare after)
    let typing_ms = |h: &mut Harness<'static, App>| {
        let mut worst = 0.0f32;
        for c in "xyzxyzxyzx".chars() {
            h.event(Event::Text(c.to_string()));
            for _ in 0..3 {
                h.step();
                let a = h.state();
                let ms = a
                    .perf
                    .last
                    .iter()
                    .find(|(s, _)| *s == "editor")
                    .map_or(0.0, |s| s.1);
                worst = worst.max(ms);
            }
        }
        for _ in 0..30 {
            h.step();
            std::thread::sleep(Duration::from_millis(10));
            let a = h.state();
            let ms = a
                .perf
                .last
                .iter()
                .find(|(s, _)| *s == "editor")
                .map_or(0.0, |s| s.1);
            worst = worst.max(ms);
        }
        worst
    };
    let off = editor_ms(&mut h);
    let off_typing = typing_ms(&mut h);
    h.get_by_label("Diff").click();
    // the typing above (diff off) changed line 2502 too
    wait(&mut h, "diff", |a| diff_counts(a) == Some((0, 100, 501)));
    steps(&mut h, 3);
    assert!(tab(&h).diff.left.is_some());
    let on = editor_ms(&mut h);
    let on_typing = typing_ms(&mut h);
    assert!(
        tab(&h).text.contains("xyzxyzxyzxxyzxyzxyzx"),
        "typed into the editor side"
    );
    type_text(&mut h, "\nq");
    wait(&mut h, "compare after typing", |a| {
        diff_counts(a) == Some((1, 100, 501))
    });
    eprintln!(
        "diff frame cost, 5000 lines: editor part median {off:.2} ms off, {on:.2} ms on; \
         slowest while typing {off_typing:.2} ms off, {on_typing:.2} ms on"
    );
    assert!(
        on < 50.0,
        "the editor part of a frame took {on} ms with the diff on"
    );
    // a wheel over the older version scrolls both sides
    let left = tab(&h).diff.left.unwrap();
    let before = tab(&h).diff.scroll.y;
    h.event(Event::PointerMoved(left.center()));
    h.event(Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -300.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: Modifiers::NONE,
    });
    wait(&mut h, "scrolled from the left column", |a| {
        a.tabs[a.active].diff.scroll.y > before + 100.0
    });
}

#[test]
fn e2e_save_never_waits_for_the_disk_and_two_quick_saves_land_in_order() {
    let f = Fixture::new("saveworker");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    h.state_mut().settings.autosave = false;
    // a slow disk: the save thread is busy until `go` is sent
    let (go, gate) = channel::<()>();
    super::saver::run(move || {
        let _ = gate.recv_timeout(Duration::from_secs(20));
    });
    let a = h.state().active;
    h.state_mut().tabs[a].text.push_str("// one\n");
    let started = std::time::Instant::now();
    h.state_mut().save();
    h.state_mut().tabs[a].text.push_str("// two\n");
    // auto-save never writes over a change on disk: the first save is not one
    h.state_mut().autosave();
    steps(&mut h, 2);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the window waited for the disk"
    );
    assert_eq!(
        std::fs::read_to_string(&user).unwrap(),
        USER_KT,
        "not written yet"
    );
    assert!(tab(&h).dirty());
    go.send(()).unwrap();
    h.state_mut().wait_saves();
    // the second save found the first one's text on disk: its own, not a change on disk
    assert!(
        std::fs::read_to_string(&user)
            .unwrap()
            .ends_with("// one\n// two\n")
    );
    assert!(
        !tab(&h).dirty() && !tab(&h).disk_changed,
        "{}",
        h.state().status
    );
    assert_eq!(h.state().status, format!("Saved {}", user.display()));
    assert_eq!(h.state().saves_pending, 0);
}

#[test]
fn e2e_a_file_a_failed_index_change_took_out_is_read_again_without_opening_it() {
    let f = Fixture::new("index-rescan");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    h.state().index.fail_change_of(&user);
    assert_eq!(h.state().index.read().named("User").count(), 0, "taken out");
    wait(&mut h, "User.kt read again", |a| {
        a.index.read().named("User").count() == 1
    });
}

#[test]
fn e2e_a_cancelled_usage_count_is_asked_again() {
    let f = Fixture::new("count-cancelled");
    let mut h = f.harness();
    let a = h.state_mut();
    let g = a.index.read().generation;
    // a count asked, then its task cancelled by a newer hover: the reply never comes
    let (tx, rx) = channel();
    a.usages.insert("User".into(), (g, None));
    a.usages_rx.push(("User".into(), g, rx));
    drop(tx);
    a.poll_usages();
    assert!(!a.usages.contains_key("User"), "not left counting");
    assert!(a.usages_rx.is_empty());
}

#[test]
fn e2e_open_texts_share_a_tab_text_until_it_changes() {
    let f = Fixture::new("open-texts");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    let a = h.state_mut();
    let one = a.open_texts(false);
    let two = a.open_texts(false);
    assert!(
        std::sync::Arc::ptr_eq(&one[&user], &two[&user]),
        "no copy per request"
    );
    let i = a.active;
    a.tabs[i].text.push_str("// more\n");
    let three = a.open_texts(false);
    assert!(!std::sync::Arc::ptr_eq(&two[&user], &three[&user]));
    assert!(three[&user].ends_with("// more\n"));
}

#[test]
fn e2e_a_late_search_of_the_old_project_never_fills_the_new_one() {
    let f = Fixture::new("switch-late-find");
    let mut h = f.harness();
    let (tx, rx) = channel();
    h.state_mut().find_rx = Some(rx);
    let other = f.path("app");
    let ctx = h.ctx.clone();
    h.state_mut().switch_project(&other, &ctx);
    let _ = tx.send(vec![found_line(
        &f.path("app/src/main/java/com/demo/data/User.kt"),
        USER_KT,
        0,
    )]);
    steps(&mut h, 5);
    assert!(h.state().find_rx.is_none());
    assert!(
        h.state().found.is_empty(),
        "the old project's answer is not shown"
    );
}

#[test]
fn e2e_a_refactor_waits_for_a_save_on_its_way() {
    let f = Fixture::new("refactor-waits-save");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    place_cursor(&mut h, "class User(", 6);
    key(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::R);
    for _ in 0.."User".len() {
        key(&mut h, Modifiers::NONE, Key::Backspace);
    }
    type_text(&mut h, "Person");
    key(&mut h, Modifiers::NONE, Key::Enter);
    wait(&mut h, "rename preview", |a| {
        matches!(a.refactor, Some(refactor_ui::Refactor::Preview(_)))
    });
    // the save thread is busy: a save of User.kt waits behind it
    let (go, gate) = channel::<()>();
    saver::run(move || {
        let _ = gate.recv_timeout(Duration::from_secs(5));
    });
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        let _ = go.send(());
    });
    h.state_mut().save_tab(false);
    assert_eq!(h.state().saves_pending, 1);
    h.get_by_label("Apply").click();
    steps(&mut h, 3);
    h.state_mut().wait_saves();
    let person = f.path("app/src/main/java/com/demo/data/Person.kt");
    assert!(person.exists());
    assert!(!user.exists(), "the save landed first, not after the move");
}

#[test]
fn e2e_usages_are_not_asked_for_while_typing_only_after_the_pause() {
    let f = Fixture::new("xref-typing");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    let a = h.state_mut();
    let i = a.active;
    a.tabs[i].text.insert_str(0, "// typed above\n");
    a.tabs[i].mark_edited();
    let asked = |a: &App| {
        let t = &a.tabs[a.active];
        a.xref.asked_for(&t.path, t.rev, a.index.read().generation)
    };
    a.count_decl_usages();
    assert!(!asked(a), "its symbols still sit at the old offsets");
    a.settle(true);
    a.count_decl_usages();
    assert!(asked(a));
}

/// Keeps the save thread busy for `ms` (a slow disk): saves sent meanwhile wait behind it.
fn slow_disk(ms: u64) {
    let (go, gate) = channel::<()>();
    saver::run(move || {
        let _ = gate.recv_timeout(Duration::from_secs(5));
    });
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(ms));
        let _ = go.send(());
    });
}

/// Opens User.kt with auto-save off, types `typed` at its end and presses ⌘S on a slow disk.
fn save_on_a_slow_disk(f: &Fixture, h: &mut Harness<'static, App>, typed: &str) -> PathBuf {
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(h, &user);
    let a = h.state_mut();
    a.settings.autosave = false;
    let i = a.active;
    a.tabs[i].text.push_str(typed);
    slow_disk(300);
    a.save_tab(false);
    assert_eq!(a.saves_pending, 1);
    user
}

#[test]
fn e2e_revert_right_after_a_save_keeps_what_was_saved() {
    let f = Fixture::new("revert-after-save");
    let mut h = f.harness();
    let user = save_on_a_slow_disk(&f, &mut h, "// one\n");
    h.state_mut().revert();
    h.state_mut().wait_saves();
    let disk = std::fs::read_to_string(&user).unwrap();
    assert!(disk.ends_with("// one\n"));
    assert_eq!(tab(&h).text, disk, "the tab and the disk agree");
    assert!(!tab(&h).dirty());
}

#[test]
fn e2e_a_git_revert_or_checkout_lets_a_save_on_its_way_land_first() {
    let f = Fixture::new("git-after-save");
    let mut h = f.harness();
    let root = f.root.clone();
    let user = save_on_a_slow_disk(&f, &mut h, "// one\n");
    h.state_mut().revert_file(
        &root,
        git_ui::Revert::Working {
            path: user.clone(),
            untracked: false,
        },
    );
    h.state_mut().wait_saves();
    assert_eq!(std::fs::read_to_string(&user).unwrap(), USER_KT, "reverted");
    let a = h.state_mut();
    let i = a.active;
    a.tabs[i].text.push_str("// two\n");
    slow_disk(300);
    a.save_tab(false);
    assert_eq!(a.saves_pending, 1);
    a.git_command(&["checkout", "--", "app/src/main/java/com/demo/data/User.kt"]);
    a.wait_saves();
    assert_eq!(
        std::fs::read_to_string(&user).unwrap(),
        USER_KT,
        "checked out"
    );
}

#[test]
fn e2e_a_save_that_lands_after_more_typing_keeps_the_newer_symbols_in_the_index() {
    let f = Fixture::new("save-index");
    let mut h = f.harness();
    save_on_a_slow_disk(&f, &mut h, "// one\n");
    let a = h.state_mut();
    let i = a.active;
    a.tabs[i].text.push_str("class Typed\n");
    a.tabs[i].mark_edited();
    a.settle(true);
    a.wait_saves();
    a.index.settle();
    assert_eq!(a.index.read().named("Typed").count(), 1);
}

/// Whether the index holds the very symbols the tab of `path` read (not a copy, not a second
/// read of the text).
fn index_shares_tab_symbols(a: &App, path: &Path) -> bool {
    let t = a.tabs.iter().find(|t| t.path == path).unwrap();
    let index = a.index.read();
    let (tab, indexed): (&crate::kotlin::FileSyms, &crate::kotlin::FileSyms) =
        (&t.syms, &index.files[path]);
    std::ptr::eq(tab, indexed)
}

#[test]
fn e2e_a_typing_pause_gives_the_index_the_tabs_symbols_not_a_copy() {
    let f = Fixture::new("settle-shares");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    let a = h.state_mut();
    let i = a.active;
    a.tabs[i].text.push_str("class Typed\n");
    a.tabs[i].mark_edited();
    a.settle(true);
    a.index.settle();
    assert_eq!(a.index.read().named("Typed").count(), 1);
    assert!(index_shares_tab_symbols(a, &user));
}

#[test]
fn e2e_a_disk_event_with_the_tabs_own_text_keeps_the_tabs_symbols_in_the_index() {
    let f = Fixture::new("disk-shares");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    // the file is written again with the tab's text (a save of it, a tool touching it)
    watcher_live(&mut h, &user);
    h.state().index.settle();
    assert!(index_shares_tab_symbols(h.state(), &user));
}

#[test]
fn e2e_a_project_index_ready_after_a_tab_opened_takes_the_tabs_symbols() {
    let f = Fixture::new("ready-shares");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    // the project's index arrives from its worker while the tab is open
    let project = crate::project::Project::open(&f.root);
    let index = Index::build(&project.files);
    let ctx = h.ctx.clone();
    let a = h.state_mut();
    a.project_ready(project, index, None, &ctx);
    a.index.settle();
    assert!(index_shares_tab_symbols(a, &user));
}

#[test]
fn e2e_a_save_keeps_the_symbols_read_at_the_typing_pause_without_reading_again() {
    let f = Fixture::new("save-no-rescan");
    let mut h = f.harness();
    let user = save_on_a_slow_disk(&f, &mut h, "class Saved\n");
    let a = h.state_mut();
    let i = a.active;
    a.tabs[i].mark_edited();
    a.settle(true);
    a.index.settle();
    a.wait_saves();
    a.index.settle();
    assert_eq!(a.index.read().named("Saved").count(), 1);
    assert!(
        index_shares_tab_symbols(a, &user),
        "the save read the text again"
    );
}

#[test]
fn e2e_closing_a_tab_right_after_save_waits_for_the_save() {
    let f = Fixture::new("close-after-save");
    let mut h = f.harness();
    let user = save_on_a_slow_disk(&f, &mut h, "// one\n");
    let a = h.state_mut();
    a.close_tab(a.active);
    assert!(
        a.tabs.iter().any(|t| t.path == user),
        "it closes once the save landed"
    );
    a.wait_saves();
    assert!(a.tabs.iter().all(|t| t.path != user), "{}", a.status);
    assert!(
        std::fs::read_to_string(&user)
            .unwrap()
            .ends_with("// one\n")
    );
}

#[test]
fn e2e_a_close_whose_save_did_not_write_needs_a_fresh_choice() {
    let f = Fixture::new("close-save-failed");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    let a = h.state_mut();
    a.settings.autosave = false;
    let i = a.active;
    a.tabs[i].text.push_str("// typed\n");
    // "Keep my version (save)" was picked and the save did not write
    a.close_asked = true;
    a.close_after_saves = true;
    steps(&mut h, 2);
    assert!(
        h.query_by_label("Keep a copy and close").is_some(),
        "asked again"
    );
    // the edits go away some other way (saved elsewhere, reverted)
    let a = h.state_mut();
    let i = a.active;
    a.tabs[i].saved = a.tabs[i].text.clone();
    steps(&mut h, 3);
    assert!(!h.state().close_ok, "no close without a fresh choice");
}

#[test]
fn e2e_a_translation_write_lets_a_save_of_its_file_land_first() {
    let f = Fixture::new("translation-after-save");
    let hindi = f.path("app/src/main/res/values-hi/strings.xml");
    for (dir, text) in [("values", "Hi"), ("values-hi", "Namaste")] {
        let p = f.path(&format!("app/src/main/res/{dir}/strings.xml"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let xml = format!(
            "<resources>\n    <string name=\"hi\">{text}</string>\n    <string name=\"bye\">{text}</string>\n</resources>\n"
        );
        std::fs::write(&p, xml).unwrap();
    }
    let mut h = f.harness();
    wait(&mut h, "resources", |a| {
        a.res.get("string", "hi").len() == 2
    });
    let ctx = h.ctx.clone();
    h.state_mut().run(Action::Translations, &ctx);
    steps(&mut h, 3);
    open(&mut h, &hindi);
    let a = h.state_mut();
    a.settings.autosave = false;
    let i = a.active;
    a.tabs[i].text = a.tabs[i].text.replacen("Namaste", "Pranam", 1);
    slow_disk(300);
    a.save_tab(false);
    a.write_translation("bye".into(), 1, "Alvida");
    a.wait_saves();
    let disk = std::fs::read_to_string(&hindi).unwrap();
    assert!(disk.contains("Pranam") && disk.contains("Alvida"), "{disk}");
}

/// A project with `hi` and `bye` in values and values-hi, its translations table shown:
/// (the harness, values-hi/strings.xml).
fn translations_fixture(f: &Fixture) -> (Harness<'static, App>, PathBuf) {
    let hindi = f.path("app/src/main/res/values-hi/strings.xml");
    for (dir, text) in [("values", "Hi"), ("values-hi", "Namaste")] {
        let p = f.path(&format!("app/src/main/res/{dir}/strings.xml"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let xml = format!(
            "<resources>\n    <string name=\"hi\">{text}</string>\n    <string name=\"bye\">{text}</string>\n</resources>\n"
        );
        std::fs::write(&p, xml).unwrap();
    }
    let mut h = f.harness();
    wait(&mut h, "resources", |a| {
        a.res.get("string", "hi").len() == 2
    });
    let ctx = h.ctx.clone();
    h.state_mut().run(Action::Translations, &ctx);
    steps(&mut h, 3);
    (h, hindi)
}

#[test]
fn e2e_a_translation_waiting_for_a_save_does_not_run_over_its_file_opened_and_typed_in_meanwhile()
{
    let f = Fixture::new("translation-opened-after");
    let (mut h, hindi) = translations_fixture(&f);
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    h.state_mut().write_translation("bye".into(), 1, "Alvida");
    // values-hi/strings.xml was not open when it was asked for
    open(&mut h, &hindi);
    let a = h.state_mut();
    let i = a.active;
    a.tabs[i].text = a.tabs[i].text.replacen("Namaste", "Pranam", 1);
    a.tabs[i].mark_edited();
    unstick.send(()).unwrap();
    a.wait_saves();
    let disk = std::fs::read_to_string(&hindi).unwrap();
    assert!(!disk.contains("Alvida"), "{disk}");
    assert!(a.tabs[i].text.contains("Pranam"));
    let notices: Vec<&str> = a.notices.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        notices,
        ["Translation of bye in values-hi did not run: strings.xml changed meanwhile"]
    );
}

#[test]
fn e2e_a_translation_behind_an_action_that_changed_a_tab_still_stops_for_its_file_typed_in() {
    let f = Fixture::new("translation-behind");
    let (mut h, hindi) = translations_fixture(&f);
    let (user, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let a = h.state_mut();
    // the action before it changes User.kt's text
    let typed = user.clone();
    a.settle_saves("Rename A → B", move |a: &mut App| {
        let i = a.tabs.iter().position(|t| t.path == typed).unwrap();
        a.tabs[i].text.push_str("// renamed\n");
        a.tabs[i].mark_edited();
    });
    a.write_translation("bye".into(), 1, "Alvida");
    unstick.send(()).unwrap();
    saver::wait();
    a.poll_saves();
    assert_eq!(a.after_saves.len(), 1, "the rename ran: {}", a.status);
    // values-hi/strings.xml opened and typed in before the translation's turn
    a.open_file(&hindi, None);
    let i = a.active;
    a.tabs[i].text = a.tabs[i].text.replacen("Namaste", "Pranam", 1);
    a.tabs[i].mark_edited();
    a.wait_saves();
    assert!(!std::fs::read_to_string(&hindi).unwrap().contains("Alvida"));
    let notices: Vec<&str> = a.notices.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        notices,
        ["Translation of bye in values-hi did not run: strings.xml changed meanwhile"]
    );
}

#[test]
fn e2e_a_translation_waiting_for_a_save_runs_when_its_file_was_only_opened_meanwhile() {
    let f = Fixture::new("translation-opened-clean");
    let (mut h, hindi) = translations_fixture(&f);
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    h.state_mut().write_translation("bye".into(), 1, "Alvida");
    open(&mut h, &hindi);
    let a = h.state_mut();
    unstick.send(()).unwrap();
    a.wait_saves();
    let disk = std::fs::read_to_string(&hindi).unwrap();
    assert!(disk.contains("Alvida"), "{disk}");
    assert!(a.notices.is_empty(), "{:?}", a.notices);
}

#[test]
fn e2e_a_translation_is_not_written_under_its_file_open_with_unsaved_typing() {
    let f = Fixture::new("translation-unsaved");
    let (mut h, hindi) = translations_fixture(&f);
    open(&mut h, &hindi);
    let a = h.state_mut();
    a.settings.autosave = false;
    let i = a.active;
    a.tabs[i].text = a.tabs[i].text.replacen("Namaste", "Pranam", 1);
    a.tabs[i].mark_edited();
    let before = std::fs::read_to_string(&hindi).unwrap();
    a.write_translation("bye".into(), 1, "Alvida");
    assert_eq!(std::fs::read_to_string(&hindi).unwrap(), before);
    assert!(a.status.contains("has unsaved changes"), "{}", a.status);
    // saved, it is written
    a.save_tab(false);
    a.wait_saves();
    a.write_translation("bye".into(), 1, "Alvida");
    let disk = std::fs::read_to_string(&hindi).unwrap();
    assert!(disk.contains("Pranam") && disk.contains("Alvida"), "{disk}");
}

#[test]
fn e2e_an_undo_waiting_for_a_save_does_not_run_over_a_file_opened_and_typed_in_meanwhile() {
    let f = Fixture::new("undo-opened-after");
    let mut h = f.harness();
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    let person = f.path("app/src/main/java/com/demo/data/Person.kt");
    let old = f.path("app/src/main/java/com/demo/data/Human.kt");
    std::fs::write(&person, "class Person\n").unwrap();
    // a rename of Human.kt to Person.kt that also changed UserCard.kt
    let files = vec![(card.clone(), "old card\n".into())];
    h.state_mut().undo = Some(refactor_ui::Undo::of(&old, &person, files));
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    h.state_mut().undo_refactor();
    // UserCard.kt was not open when it was asked for
    open(&mut h, &card);
    let a = h.state_mut();
    let i = a.active;
    a.tabs[i].text.push_str("// typed after\n");
    a.tabs[i].mark_edited();
    unstick.send(()).unwrap();
    a.wait_saves();
    assert_eq!(std::fs::read_to_string(&card).unwrap(), CARD_KT);
    assert!(a.tabs[i].text.ends_with("// typed after\n"));
    assert!(person.exists() && !old.exists(), "not moved back");
    let notices: Vec<&str> = a.notices.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(notices, ["Undo did not run: UserCard.kt changed meanwhile"]);
    assert!(a.undo.is_some(), "the undo can run later");
    // the file it moves back, opened and typed in while it waits again
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    h.state_mut().undo_refactor();
    open(&mut h, &person);
    let a = h.state_mut();
    let i = a.active;
    a.tabs[i].text.push_str("// typed after\n");
    a.tabs[i].mark_edited();
    unstick.send(()).unwrap();
    a.wait_saves();
    assert!(person.exists() && !old.exists(), "not moved back");
    assert_eq!(
        a.notices.last().map(|(n, _)| n.as_str()),
        Some("Undo did not run: Person.kt changed meanwhile")
    );
}

#[test]
fn e2e_a_git_revert_and_a_rename_waiting_for_a_save_stop_for_their_file_opened_and_typed_in() {
    let f = Fixture::new("after-saves-targets");
    let mut h = f.harness();
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    let (_, unstick) = save_on_a_stuck_disk(&f, &mut h);
    let root = f.root.clone();
    let revert = git_ui::Revert::Working {
        path: card.clone(),
        untracked: false,
    };
    h.state_mut().revert_file(&root, revert);
    h.state_mut().ask_rename("name", "title", std::slice::from_ref(&card));
    // UserCard.kt was not open when they were asked for
    open(&mut h, &card);
    let a = h.state_mut();
    let i = a.active;
    a.tabs[i].text.push_str("// typed after\n");
    a.tabs[i].mark_edited();
    unstick.send(()).unwrap();
    a.wait_saves();
    assert_eq!(std::fs::read_to_string(&card).unwrap(), CARD_KT);
    assert!(a.tabs[i].text.ends_with("// typed after\n"));
    let notices: Vec<&str> = a.notices.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        notices,
        [
            "Git revert UserCard.kt did not run: UserCard.kt changed meanwhile",
            "Rename name → title did not run: UserCard.kt changed meanwhile"
        ]
    );
}

#[test]
fn e2e_extract_string_and_a_new_activity_never_write_under_unsaved_typing() {
    let f = Fixture::new("assist-unsaved");
    let write = |rel: &str, text: &str| {
        let p = f.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, text).unwrap();
        p
    };
    write(
        "app/build.gradle.kts",
        "plugins { id(\"com.android.application\") }\nandroid {\n    namespace = \"com.demo\"\n}\n",
    );
    let manifest = write(
        "app/src/main/AndroidManifest.xml",
        "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\">\n    <application>\n    </application>\n</manifest>\n",
    );
    let strings = write(
        "app/src/main/res/values/strings.xml",
        "<resources>\n</resources>\n",
    );
    let counter = write(
        "app/src/main/java/com/demo/ui/Counter.kt",
        "package com.demo.ui\n\n@Composable\nfun Counter() {\n    Text(\"Hello there\")\n}\n",
    );
    let mut h = f.harness();
    h.state_mut().settings.autosave = false;
    for p in [&strings, &manifest] {
        open(&mut h, p);
        let a = h.state_mut();
        let i = a.active;
        a.tabs[i].text.push_str("<!-- typed -->\n");
        a.tabs[i].mark_edited();
    }
    // the string is not extracted: strings.xml and the code stay as they were
    open(&mut h, &counter);
    place_cursor(&mut h, "Hello there", 3);
    key(&mut h, Modifiers::ALT, Key::Enter);
    h.get_by_label("Extract string resource `hello_there`")
        .click();
    steps(&mut h, 3);
    assert!(
        h.state().status.contains("strings.xml has unsaved changes"),
        "{}",
        h.state().status
    );
    assert_eq!(std::fs::read_to_string(&strings).unwrap(), "<resources>\n</resources>\n");
    assert!(tab(&h).text.contains("Text(\"Hello there\")"));
    // the Activity is made, the manifest left for its tab
    let before = std::fs::read_to_string(&manifest).unwrap();
    key(&mut h, Modifiers::COMMAND, Key::N);
    type_text(&mut h, "Settings");
    h.get_by_label("Activity (Compose, added to the manifest)")
        .click();
    steps(&mut h, 2);
    h.get_by_label("Create").click();
    steps(&mut h, 3);
    assert!(f.path("app/src/main/java/com/demo/ui/SettingsActivity.kt").exists());
    assert_eq!(std::fs::read_to_string(&manifest).unwrap(), before);
    assert!(
        h.state().status.ends_with("add it to AndroidManifest.xml yourself"),
        "{}",
        h.state().status
    );
}

#[test]
fn a_found_line_offset_from_another_version_of_the_file_never_panics() {
    let l = found_line(Path::new("/p/A.kt"), "é\nab", 1);
    assert_eq!((l.offset, l.line, l.text.as_str()), (0, 1, "é"));
    let l = found_line(Path::new("/p/A.kt"), "ab", 9);
    assert_eq!((l.offset, l.line), (2, 1));
}

/// The active tab's file and the 0-based line of its cursor.
fn at_line(a: &App) -> (PathBuf, usize) {
    let t = &a.tabs[a.active];
    (t.path.clone(), t.text[..t.cursor.min(t.text.len())].matches('\n').count())
}

#[test]
fn e2e_diff_jumps_change_by_change_and_on_to_the_next_changed_file() {
    let f = Fixture::new("diffjump");
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    // two changes in User.kt (lines 3 and 6), one in UserCard.kt (line 7)
    std::fs::write(&user, USER_KT.replace("var age", "val age").replace("emptyList()", "listOf()")).unwrap();
    std::fs::write(&card, CARD_KT.replace("mutableStateOf(0)", "mutableStateOf(1)")).unwrap();
    let mut h = f.harness();
    open(&mut h, &user);
    wait(&mut h, "git status", |a| {
        a.git.changes.as_ref().is_some_and(|c| c.repo && c.working.len() == 2)
    });
    h.get_by_label("Diff").click();
    wait(&mut h, "compared", |a| diff_counts(a) == Some((0, 0, 2)));
    steps(&mut h, 2);
    h.get_by_label("2 changes");
    // F7: the first change, then the second, each at the cursor and flashing
    key(&mut h, Modifiers::NONE, Key::F7);
    assert_eq!(at_line(h.state()), (user.clone(), 2));
    h.get_by_label("Change 1 of 2");
    assert!(tab(&h).diff.flash_now().is_some(), "the change flashes");
    key(&mut h, Modifiers::NONE, Key::F7);
    assert_eq!(at_line(h.state()), (user.clone(), 5));
    h.get_by_label("Change 2 of 2");
    // past the last change: the next changed file opens with Diff on, at its first change
    key(&mut h, Modifiers::NONE, Key::F7);
    wait(&mut h, "landed in UserCard.kt", |a| {
        a.tabs[a.active].path == card && a.tabs[a.active].diff.cur == Some(0)
    });
    steps(&mut h, 3);
    assert!(tab(&h).diff.on);
    assert_eq!(at_line(h.state()), (card.clone(), 6));
    h.get_by_label("Change 1 of 1");
    // Shift+F7 before its first change: back to User.kt at its LAST change
    key(&mut h, Modifiers::SHIFT, Key::F7);
    wait(&mut h, "back in User.kt", |a| {
        a.tabs[a.active].path == user && a.tabs[a.active].diff.cur == Some(1)
    });
    steps(&mut h, 3);
    assert_eq!(at_line(h.state()), (user.clone(), 5));
    // Cmd+Shift+[ is Previous change too; before the first change of the first file it stays
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::OpenBracket);
    assert_eq!(at_line(h.state()), (user.clone(), 2));
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::OpenBracket);
    assert_eq!(at_line(h.state()), (user.clone(), 2), "nowhere before the first change");
    assert!(h.state().status.starts_with("That was the first change"), "{}", h.state().status);
    // Cmd+Shift+] and the toolbar arrow are Next change
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::CloseBracket);
    assert_eq!(at_line(h.state()), (user.clone(), 5));
    h.get_by_label(crate::icons::ARROW_UP).click();
    steps(&mut h, 3);
    assert_eq!(at_line(h.state()), (user, 2), "the Previous change arrow");
}

#[test]
fn e2e_diff_jump_from_a_file_without_changes_goes_to_the_first_changed_file() {
    let f = Fixture::new("diffjumpnone");
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    std::fs::write(&card, CARD_KT.replace("mutableStateOf(0)", "mutableStateOf(1)")).unwrap();
    let mut h = f.harness();
    open(&mut h, &user);
    wait(&mut h, "git status", |a| {
        a.git.changes.as_ref().is_some_and(|c| c.repo && c.working.len() == 1)
    });
    // Diff off: F7 says what to do and goes nowhere
    key(&mut h, Modifiers::NONE, Key::F7);
    assert_eq!(at_line(h.state()).0, user);
    assert!(h.state().status.starts_with("Turn Diff on"), "{}", h.state().status);
    h.get_by_label("Diff").click();
    wait(&mut h, "compared", |a| diff_counts(a) == Some((0, 0, 0)));
    key(&mut h, Modifiers::NONE, Key::F7);
    wait(&mut h, "landed in UserCard.kt", |a| {
        a.tabs[a.active].path == card && a.tabs[a.active].diff.cur == Some(0)
    });
    steps(&mut h, 3);
    assert_eq!(at_line(h.state()), (card, 6));
    // the last change of the last changed file: it stays and says so
    key(&mut h, Modifiers::NONE, Key::F7);
    assert!(h.state().status.starts_with("That was the last change"), "{}", h.state().status);
}

#[test]
fn e2e_diff_panel_jumps_through_its_changes_file_after_file() {
    let f = Fixture::new("diffpaneljump");
    let mut h = f.harness();
    steps(&mut h, 2);
    let text = "diff --git a/A.kt b/A.kt\n--- a/A.kt\n+++ b/A.kt\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n@@ -9,2 +9,2 @@\n x\n-y\n+Y\ndiff --git a/B.kt b/B.kt\n--- a/B.kt\n+++ b/B.kt\n@@ -1 +1,2 @@\n p\n+q\n";
    h.state_mut().show_diff_text("Diff: two files".into(), text.into());
    steps(&mut h, 3);
    h.get_by_label("3 changes");
    key(&mut h, Modifiers::NONE, Key::F7);
    h.get_by_label("Change 1 of 3");
    key(&mut h, Modifiers::NONE, Key::F7);
    key(&mut h, Modifiers::NONE, Key::F7);
    h.get_by_label("Change 3 of 3");
    assert_eq!(h.state().git.panel_cur, Some(2), "the change in the second file");
    key(&mut h, Modifiers::NONE, Key::F7);
    assert_eq!(h.state().git.panel_cur, Some(2), "it stays at the last change");
    assert!(h.state().status.starts_with("That was the last change"), "{}", h.state().status);
    key(&mut h, Modifiers::SHIFT, Key::F7);
    h.get_by_label("Change 2 of 3");
    // the unified layout counts its own lines: the place starts over
    h.get_by_label("Side by side").click();
    steps(&mut h, 3);
    h.get_by_label("3 changes");
    key(&mut h, Modifiers::NONE, Key::F7);
    h.get_by_label("Change 1 of 3");
}

#[test]
fn e2e_diff_jump_passes_over_a_file_without_changes_and_lands_in_an_open_tab() {
    let f = Fixture::new("diffjumppass");
    let gradle = f.path("app/build.gradle.kts");
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    // git order: app/build.gradle.kts (a change), User.kt (only line ends: no change), UserCard.kt
    std::fs::write(&gradle, "plugins { id(\"com.android.application\") }\n").unwrap();
    std::fs::write(&user, USER_KT.replace('\n', "\r\n")).unwrap();
    std::fs::write(&card, CARD_KT.replace("mutableStateOf(0)", "mutableStateOf(1)")).unwrap();
    let mut h = f.harness();
    // UserCard.kt is open and compared already: the jump lands in that tab
    open(&mut h, &card);
    wait(&mut h, "git status", |a| {
        a.git.changes.as_ref().is_some_and(|c| c.repo && c.working.len() == 3)
    });
    h.get_by_label("Diff").click();
    wait(&mut h, "card compared", |a| diff_counts(a) == Some((0, 0, 1)));
    open(&mut h, &gradle);
    h.get_by_label("Diff").click();
    wait(&mut h, "gradle compared", |a| {
        a.tabs[a.active].path == gradle && diff_view(a).is_some_and(|v| !v.change_rows.is_empty())
    });
    key(&mut h, Modifiers::NONE, Key::F7);
    assert_eq!(at_line(h.state()), (gradle.clone(), 0));
    // Alt+F7 is Find references, not a jump
    let cur = tab(&h).diff.cur;
    h.state_mut().bottom = super::Bottom::Problems;
    key(&mut h, Modifiers::ALT, Key::F7);
    assert_eq!(tab(&h).diff.cur, cur);
    assert_eq!(at_line(h.state()).0, gradle);
    assert!(h.state().bottom == super::Bottom::Find, "Find references ran");
    // past the change: User.kt has no changes and is passed over; UserCard.kt is open already
    key(&mut h, Modifiers::NONE, Key::F7);
    wait(&mut h, "landed in UserCard.kt", |a| {
        a.tabs[a.active].path == card && a.tabs[a.active].diff.cur == Some(0)
    });
    steps(&mut h, 3);
    assert_eq!(at_line(h.state()), (card.clone(), 6));
    assert!(h.state().land_jump.is_none());
    // Back goes to where the walk started, not to the file passed over
    key(&mut h, Modifiers::COMMAND, Key::OpenBracket);
    assert_eq!(at_line(h.state()).0, gradle);
}

#[test]
fn e2e_diff_jump_starts_from_the_cursor_after_it_moved_and_skips_a_hidden_panel() {
    let f = Fixture::new("diffjumpcursor");
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    std::fs::write(&user, USER_KT.replace("var age", "val age").replace("emptyList()", "listOf()")).unwrap();
    let mut h = f.harness();
    open(&mut h, &user);
    wait(&mut h, "git status", |a| a.git.changes.as_ref().is_some_and(|c| c.repo));
    h.get_by_label("Diff").click();
    wait(&mut h, "compared", |a| diff_counts(a) == Some((0, 0, 2)));
    key(&mut h, Modifiers::NONE, Key::F7);
    key(&mut h, Modifiers::NONE, Key::F7);
    assert_eq!(at_line(h.state()), (user.clone(), 5));
    // the cursor goes back to the top: Next goes to the first change again, not past the last
    h.state_mut().open_file(&user, Some(0));
    steps(&mut h, 3);
    key(&mut h, Modifiers::NONE, Key::F7);
    assert_eq!(at_line(h.state()), (user.clone(), 2));
    // a commit diff hidden by focus mode does not take the keys
    h.state_mut().show_diff_text("Diff: x".into(), "@@ -1 +1 @@\n-a\n+b\n".into());
    h.state_mut().focus = true;
    steps(&mut h, 2);
    key(&mut h, Modifiers::NONE, Key::F7);
    assert_eq!(at_line(h.state()), (user, 5), "the tab diff moved");
    assert_eq!(h.state().git.panel_cur, None);
}

#[test]
fn e2e_diff_walk_passes_over_a_file_it_cannot_open_and_comes_back_when_nothing_is_left() {
    let f = Fixture::new("diffwalk");
    let gradle = f.path("app/build.gradle.kts");
    let bin = f.path("app/src/main/java/com/demo/data/Blob.dat");
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    // git order: build.gradle.kts, User.kt, UserCard.kt (line ends only), then the untracked
    // Blob.dat (not text)
    std::fs::write(&gradle, "plugins { id(\"com.android.application\") }\n").unwrap();
    std::fs::write(&bin, [0xff, 0xfe, 0x00, 0x81]).unwrap();
    std::fs::write(&user, USER_KT.replace("var age", "val age")).unwrap();
    std::fs::write(&card, CARD_KT.replace('\n', "\r\n")).unwrap();
    let mut h = f.harness();
    open(&mut h, &gradle);
    // the library index ends with a status line of its own: let it finish first
    wait(&mut h, "git status and libraries", |a| {
        a.git.changes.as_ref().is_some_and(|c| c.repo && c.working.len() == 4) && a.libs_rx.is_none()
    });
    h.get_by_label("Diff").click();
    wait(&mut h, "compared", |a| diff_view(a).is_some_and(|v| v.change_rows.len() == 1));
    key(&mut h, Modifiers::NONE, Key::F7);
    key(&mut h, Modifiers::NONE, Key::F7);
    wait(&mut h, "landed in User.kt", |a| {
        a.tabs[a.active].path == user && a.tabs[a.active].diff.cur == Some(0)
    });
    // past User.kt's only change: UserCard.kt has no changes, Blob.dat cannot be opened and
    // nothing comes after it, so the walk goes back to User.kt and says what it passed over
    steps(&mut h, 3);
    key(&mut h, Modifiers::NONE, Key::F7);
    wait(&mut h, "back in User.kt", |a| {
        a.tabs[a.active].path == user && a.land_jump.is_none() && a.status.starts_with("That was")
    });
    let s = &h.state().status;
    assert!(s.contains("UserCard.kt (no changes)") && s.contains("Blob.dat (cannot open)"), "{s}");
    assert_eq!(at_line(h.state()), (user.clone(), 2), "where the walk started");
    // the tab it opened only to pass over is closed again, and neither file is in Recent
    assert!(!h.state().tabs.iter().any(|t| t.path == card));
    assert!(!h.state().recent.contains(&card) && !h.state().recent.contains(&bin));
    // Previous before User.kt's first change walks back into build.gradle.kts at its last change
    key(&mut h, Modifiers::SHIFT, Key::F7);
    wait(&mut h, "back in build.gradle.kts", |a| {
        a.tabs[a.active].path == gradle && a.tabs[a.active].diff.cur == Some(0)
    });
    steps(&mut h, 3);
    assert_eq!(at_line(h.state()), (gradle.clone(), 0));
    // Back returns to where that walk started (the walk that found nothing added no entry)
    key(&mut h, Modifiers::COMMAND, Key::OpenBracket);
    assert_eq!(at_line(h.state()).0, user);
}

#[test]
fn e2e_diff_jump_details_alias_keys_dropped_walk_and_panel_previous() {
    let f = Fixture::new("diffjumpdetails");
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    std::fs::write(&user, USER_KT.replace("var age", "val age").replace("emptyList()", "listOf()")).unwrap();
    let mut h = f.harness();
    open(&mut h, &user);
    wait(&mut h, "git status", |a| a.git.changes.as_ref().is_some_and(|c| c.repo));
    h.get_by_label("Diff").click();
    wait(&mut h, "compared", |a| diff_counts(a) == Some((0, 0, 2)));
    // Cmd+Shift+} / { (the shifted keys) are Next / Previous change too
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::CloseCurlyBracket);
    assert_eq!(at_line(h.state()), (user.clone(), 2));
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::CloseCurlyBracket);
    assert_eq!(at_line(h.state()), (user.clone(), 5));
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::OpenCurlyBracket);
    assert_eq!(at_line(h.state()), (user.clone(), 2));
    // a walk waiting for a file that is no longer the active tab is dropped
    h.state_mut().land_jump = Some(super::diff_view::Land {
        path: card,
        forward: true,
        origin: (user.clone(), 0),
        passed: Vec::new(),
        opened: Vec::new(),
    });
    steps(&mut h, 2);
    assert!(h.state().land_jump.is_none());
    assert_eq!(at_line(h.state()).0, user);
    // no PR base: every file would say so, so F7 says it once and stays
    h.get_by_label("PR base").click();
    wait(&mut h, "no base", |a| a.tabs[a.active].diff.note.as_ref().is_some_and(|n| n.starts_with("No base")));
    key(&mut h, Modifiers::NONE, Key::F7);
    assert!(h.state().status.starts_with("No base"), "{}", h.state().status);
    assert_eq!(at_line(h.state()).0, user);
    assert!(h.state().land_jump.is_none());
    // the panel: Previous with nothing picked goes to its last change
    let text = "@@ -1,3 +1,3 @@\n-a\n+A\n b\n-c\n+C\n d\n-e\n+E\n";
    h.state_mut().show_diff_text("Diff: three".into(), text.into());
    steps(&mut h, 3);
    key(&mut h, Modifiers::SHIFT, Key::F7);
    h.get_by_label("Change 3 of 3");
}

#[test]
fn e2e_diff_jump_over_a_removal_at_the_end_and_two_jumps_in_one_frame() {
    let f = Fixture::new("diffjumpend");
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    // line 3 changed, the last two lines removed, and no newline at the end
    std::fs::write(
        &user,
        "package com.demo.data\n\ndata class User(val name: String, val age: Int)\n\nclass UserRepository {",
    )
    .unwrap();
    let mut h = f.harness();
    open(&mut h, &user);
    wait(&mut h, "git status", |a| a.git.changes.as_ref().is_some_and(|c| c.repo));
    h.get_by_label("Diff").click();
    wait(&mut h, "compared", |a| diff_view(a).is_some_and(|v| v.change_rows.len() == 2));
    // two jumps before the editor paints (an arrow click and F7 in one frame): the second
    // change, not the first one twice
    h.state_mut().jump_change(true);
    h.state_mut().jump_change(true);
    steps(&mut h, 3);
    assert_eq!(tab(&h).diff.cur, Some(1), "the removal at the end");
    // past it: no other file, so it stays and says so (it does not stick on the removal)
    key(&mut h, Modifiers::NONE, Key::F7);
    assert!(h.state().status.starts_with("That was the last change"), "{}", h.state().status);
    key(&mut h, Modifiers::SHIFT, Key::F7);
    assert_eq!(tab(&h).diff.cur, Some(0));
    assert_eq!(at_line(h.state()), (user, 2));
}

#[test]
fn e2e_diff_panel_counts_rows_of_the_layout_it_shows_and_a_new_diff() {
    let f = Fixture::new("diffpanelrows");
    let mut h = f.harness();
    steps(&mut h, 2);
    // two replace hunks: unified lines 1-2 and 4-5, side-by-side rows 1 and 3
    h.state_mut().show_diff_text("Diff: rows".into(), "@@ -1,3 +1,3 @@\n-a\n+A\n x\n-b\n+B\n".into());
    steps(&mut h, 3);
    key(&mut h, Modifiers::NONE, Key::F7);
    key(&mut h, Modifiers::NONE, Key::F7);
    assert_eq!(h.state().git.panel_flash.as_ref().map(|(r, _)| r.clone()), Some(3..4), "side by side");
    h.get_by_label("Side by side").click();
    steps(&mut h, 3);
    key(&mut h, Modifiers::NONE, Key::F7);
    key(&mut h, Modifiers::NONE, Key::F7);
    assert_eq!(h.state().git.panel_flash.as_ref().map(|(r, _)| r.clone()), Some(4..6), "unified");
    // another diff: counted afresh
    h.state_mut().show_diff_text("Diff: one".into(), "@@ -1 +1 @@\n-a\n+A\n".into());
    steps(&mut h, 3);
    h.get_by_label("1 change");
}

const LM_JAVA: &str = "package android.location;\n\nimport android.app.PendingIntent;\n\npublic class LocationManager {\n    public void requestLocationUpdates(String provider, long minTimeMs, float minDistanceM, PendingIntent pendingIntent) {}\n    public void requestLocationUpdates(String provider, long minTimeMs, float minDistanceM, LocationListener listener) {}\n    public java.util.List<String> getAllProviders() { return null; }\n}\n";

const TRACKER_KT: &str = "package com.demo.loc\n\nimport android.app.PendingIntent\nimport android.location.LocationListener\nimport android.location.LocationManager\nimport android.content.Context\nimport android.app.Activity\n\ninterface Updates {\n    fun requestLocationUpdates()\n}\n\nclass Tracker(private val listener: LocationListener) : Updates {\n    private var locationManager: LocationManager? = null\n\n    override fun requestLocationUpdates() {\n        val manager = locationManager\n        val provider = \"gps\"\n        if (manager != null) {\n            manager.requestLocationUpdates(provider, 0, 0f, listener)\n        }\n    }\n\n    fun later(manager: LocationManager, pending: PendingIntent) {\n        manager.requestLocationUpdates(\"gps\", 0L, 1f, pending)\n    }\n\n    fun svc(ctx: Context, act: Activity) {\n        ctx.getSystemService(\"a\")\n        act.getSystemService(\"b\")\n    }\n\n    fun trim() {}\n\n    fun show(a: Int) {}\n    fun show(a: String) {}\n\n    fun start() {\n        show(\"x\")\n        requestLocationUpdates()\n    }\n}\n";

/// A fake Android SDK in `dir` for API 34: `android.jar` with LocationManager (compiled), and its
/// source when `sources`. False when this Mac has no javac.
fn fake_sdk(dir: &Path, sources: bool) -> bool {
    let Some(classes) = crate::classfile::tests::javac(
        &dir.join("javac"),
        &[
            ("android/location/LocationManager.java", LM_JAVA),
            (
                "android/location/LocationListener.java",
                "package android.location; public interface LocationListener { void onLocationChanged(Object l); }",
            ),
            ("android/app/PendingIntent.java", "package android.app; public class PendingIntent {}"),
            ("android/content/Context.java", CONTEXT_JAVA),
            ("android/app/Activity.java", ACTIVITY_JAVA),
        ],
    ) else {
        return false;
    };
    let jar = dir.join("platforms/android-34/android.jar");
    std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
    let mut z = zip::ZipWriter::new(std::fs::File::create(&jar).unwrap());
    for (n, b) in &classes {
        z.start_file(n.as_str(), zip::write::SimpleFileOptions::default()).unwrap();
        std::io::Write::write_all(&mut z, b).unwrap();
    }
    z.finish().unwrap();
    if sources {
        for (rel, text) in [
            ("android/location/LocationManager.java", LM_JAVA),
            ("android/content/Context.java", CONTEXT_JAVA),
            ("android/app/Activity.java", ACTIVITY_JAVA),
        ] {
            let s = dir.join("sources/android-34").join(rel);
            std::fs::create_dir_all(s.parent().unwrap()).unwrap();
            std::fs::write(s, text).unwrap();
        }
    }
    true
}

const CONTEXT_JAVA: &str = "package android.content;\n\npublic abstract class Context {\n    public Object getSystemService(String name) { return null; }\n    public String getString(int id) { return null; }\n}\n";
const ACTIVITY_JAVA: &str = "package android.app;\n\nimport android.content.Context;\n\npublic class Activity extends Context {}\n";

/// A fixture with Tracker.kt, compileSdk 34 and the fake SDK (javac is needed: it panics
/// without one).
fn sdk_fixture(name: &str, sources: bool) -> Option<(Fixture, PathBuf, PathBuf)> {
    let f = Fixture::create(name, false);
    let sdk = f.config.join("sdk");
    if !fake_sdk(&sdk, sources) {
        panic!("javac is needed for the library tests (install a JDK)");
    }
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_ANDROID_SDK", &sdk) };
    std::fs::write(f.path("app/build.gradle.kts"), "plugins { id(\"com.android.application\") }\nandroid {\n    compileSdk = 34\n}\n").unwrap();
    let tracker = f.path("app/src/main/java/com/demo/loc/Tracker.kt");
    std::fs::create_dir_all(tracker.parent().unwrap()).unwrap();
    std::fs::write(&tracker, TRACKER_KT).unwrap();
    Some((f, sdk, tracker))
}

/// F3 at `needle` (+ `extra`) in `file`, once the background resolver has read the file.
fn goto_at(h: &mut Harness<'static, App>, file: &Path, needle: &str, extra: usize) {
    open(h, file);
    wait(h, "resolved", |a| {
        let t = &a.tabs[a.active];
        a.xref.for_file(&t.path, t.rev).is_some()
    });
    place_cursor(h, needle, extra);
    key(h, Modifiers::NONE, Key::F3);
    wait(h, "the source read", |a| !a.lib_reading());
    steps(h, 3);
}

#[test]
fn e2e_goto_on_an_sdk_call_opens_its_exact_overload_not_a_project_function_of_that_name() {
    let Some((f, sdk, tracker)) = sdk_fixture("gotosdk", true) else { return };
    let mut h = f.harness();
    // manager: LocationManager, provider: String, 0, 0f, listener: LocationListener
    goto_at(&mut h, &tracker, "requestLocationUpdates(provider", 1);
    let lm = sdk.join("sources/android-34/android/location/LocationManager.java");
    assert_eq!(tab(&h).path, lm, "{}", h.state().status);
    assert!(
        tab(&h).text[tab(&h).cursor..].starts_with(
            "requestLocationUpdates(String provider, long minTimeMs, float minDistanceM, LocationListener listener)"
        ),
        "the LocationListener overload, not the PendingIntent one with as many parameters"
    );
    assert!(tab(&h).readonly, "SDK sources are read-only");
    // same count, different types, in the project: the String overload
    goto_at(&mut h, &tracker, "show(\"x\")", 1);
    assert_eq!(tab(&h).path, tracker);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("show(a: String)"));
    // an unqualified call still goes to the project's own function
    goto_at(&mut h, &tracker, "requestLocationUpdates()\n    }\n}", 1);
    assert_eq!(tab(&h).path, tracker);
    assert!(tab(&h).text[..tab(&h).cursor].ends_with("override fun "));
    assert!(h.state().fetches.started == 0, "nothing to download");
    // Find usages on the SDK call: that library call only, not the project's same-named function
    open(&mut h, &tracker);
    place_cursor(&mut h, "requestLocationUpdates(provider", 1);
    key(&mut h, Modifiers::ALT, Key::F7);
    wait(&mut h, "usages", |a| a.find_rx.is_none() && !a.found.is_empty());
    let lines: Vec<usize> = h.state().found.iter().map(|l| l.line).collect();
    assert_eq!(lines, [20], "only this overload: not the PendingIntent call, not the project's function");
    // and the PendingIntent call lists only itself
    open(&mut h, &tracker);
    place_cursor(&mut h, "requestLocationUpdates(\"gps\"", 1);
    key(&mut h, Modifiers::ALT, Key::F7);
    wait(&mut h, "usages 2", |a| a.find_rx.is_none() && a.found.iter().any(|l| l.line == 25));
    let lines: Vec<usize> = h.state().found.iter().map(|l| l.line).collect();
    assert_eq!(lines, [25]);
    // Find usages on Context.getSystemService also finds the call through Activity (a subclass)
    open(&mut h, &tracker);
    place_cursor(&mut h, "getSystemService(\"a\")", 1);
    key(&mut h, Modifiers::ALT, Key::F7);
    wait(&mut h, "usages 3", |a| a.find_rx.is_none() && a.found.iter().any(|l| l.line == 29));
    let lines: Vec<usize> = h.state().found.iter().map(|l| l.line).collect();
    assert_eq!(lines, [29, 30], "the declaring class decides, not the receiver's type");
    // a Kotlin standard type (String.trim): the standard library's, never the project's trim()
    std::fs::write(&tracker, TRACKER_KT.replace("val provider = \"gps\"", "val provider = \"gps\".trim()")).unwrap();
    h.state_mut().tabs.retain(|t| t.path != tracker);
    goto_at(&mut h, &tracker, "trim()\n        if", 1);
    assert_eq!(h.state().fetches.started, 0);
    let project_trim = tab(&h).text.find("fun trim()").unwrap() + 4;
    assert!(tab(&h).path != tracker || tab(&h).cursor != project_trim, "not the project's trim()");
    assert!(h.state().status.contains("standard library"), "{}", h.state().status);
}

#[test]
fn e2e_goto_downloads_missing_sdk_sources_once_then_uses_them() {
    let Some((f, sdk, tracker)) = sdk_fixture("gotosdkfetch", false) else { return };
    // a stand-in sdkmanager: logs each run and installs the sources
    let log = f.config.join("sdkmanager.log");
    let tool = f.config.join("sdkmanager");
    let src = f.config.join("LocationManager.java");
    std::fs::write(&src, LM_JAVA).unwrap();
    let dest = sdk.join("sources/android-34/android/location");
    std::fs::write(
        &tool,
        format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\nmkdir -p '{}' && cp '{}' '{}/'\n",
            log.display(),
            dest.display(),
            src.display(),
            dest.display()
        ),
    )
    .unwrap();
    std::process::Command::new("chmod").arg("+x").arg(&tool).status().unwrap();
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_SDKMANAGER", &tool) };
    let mut h = f.harness();
    goto_at(&mut h, &tracker, "requestLocationUpdates(provider", 1);
    assert!(h.state().status.starts_with("Downloading Android 34 SDK sources"), "{}", h.state().status);
    let lm = sdk.join("sources/android-34/android/location/LocationManager.java");
    wait(&mut h, "downloaded and opened", |a| a.tabs[a.active].path == lm);
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].contains("LocationListener listener)"));
    assert!(!tab(&h).text[tab(&h).cursor..tab(&h).cursor + 120].contains("PendingIntent"));
    let runs = std::fs::read_to_string(&log).unwrap();
    assert_eq!(runs.lines().collect::<Vec<_>>(), [format!("--sdk_root={} sources;android-34", sdk.display())]);
    // again: the sources are there now, no second download
    goto_at(&mut h, &tracker, "requestLocationUpdates(provider", 1);
    assert_eq!(tab(&h).path, lm);
    assert_eq!(h.state().fetches.started, 1);
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
}

#[test]
fn e2e_goto_a_jump_left_while_downloading_does_not_pull_back_and_find_usages_fetches() {
    let Some((f, sdk, tracker)) = sdk_fixture("gotosdkleave", false) else { return };
    // a slow stand-in sdkmanager (1 s) that installs the sources
    let tool = f.config.join("sdkmanager");
    let dest = sdk.join("sources/android-34");
    let mut script = String::from("#!/bin/sh\nsleep 1\n");
    for (rel, text) in [
        ("android/location/LocationManager.java", LM_JAVA),
        ("android/content/Context.java", CONTEXT_JAVA),
        ("android/app/Activity.java", ACTIVITY_JAVA),
    ] {
        let src = f.config.join(rel.replace('/', "_"));
        std::fs::write(&src, text).unwrap();
        let to = dest.join(rel);
        script.push_str(&format!("mkdir -p '{}' && cp '{}' '{}'\n", to.parent().unwrap().display(), src.display(), to.display()));
    }
    std::fs::write(&tool, script).unwrap();
    std::process::Command::new("chmod").arg("+x").arg(&tool).status().unwrap();
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_SDKMANAGER", &tool) };
    let mut h = f.harness();
    // Find usages before the source is here: approximate (the same class only), then exact once
    // its own download ends (Context.getSystemService is also called through Activity)
    open(&mut h, &tracker);
    wait(&mut h, "resolved", |a| {
        let t = &a.tabs[a.active];
        a.xref.for_file(&t.path, t.rev).is_some()
    });
    place_cursor(&mut h, "getSystemService(\"a\")", 1);
    key(&mut h, Modifiers::ALT, Key::F7);
    wait(&mut h, "approximate", |a| a.status.contains("approximate") && a.found.iter().any(|l| l.line == 29));
    let lines: Vec<usize> = h.state().found.iter().map(|l| l.line).collect();
    assert_eq!(lines, [29], "approximate: the same class only");
    assert_eq!(tab(&h).path, tracker, "Find usages does not open the declaration");
    wait(&mut h, "exact", |a| a.found.iter().any(|l| l.line == 30));
    let lines: Vec<usize> = h.state().found.iter().map(|l| l.line).collect();
    assert_eq!(lines, [29, 30], "searched again once the source is here");
    assert_eq!(h.state().fetches.started, 1);
    drop(h);
    drop(f);
    // a jump left while downloading (another tab made active by any path): no pull back
    let Some((f, sdk, tracker)) = sdk_fixture("gotosdkleave2", false) else { return };
    let tool = f.config.join("sdkmanager");
    let src = f.config.join("LocationManager.java");
    std::fs::write(&src, LM_JAVA).unwrap();
    let dest = sdk.join("sources/android-34/android/location");
    std::fs::write(&tool, format!("#!/bin/sh\nsleep 1\nmkdir -p '{}' && cp '{}' '{}/'\n", dest.display(), src.display(), dest.display())).unwrap();
    std::process::Command::new("chmod").arg("+x").arg(&tool).status().unwrap();
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_SDKMANAGER", &tool) };
    let mut h = f.harness();
    goto_at(&mut h, &tracker, "requestLocationUpdates(provider", 1);
    assert!(h.state().status.starts_with("Downloading"), "{}", h.state().status);
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    h.state_mut().show_file(&user, None); // not open_file: like a tab key or a restored session
    wait(&mut h, "downloaded", |a| !a.fetches.ended.is_empty());
    steps(&mut h, 10);
    assert_eq!(tab(&h).path, user);
}

#[test]
fn e2e_goto_without_any_source_shows_the_class_file_stub_at_the_overload() {
    let Some((f, _sdk, tracker)) = sdk_fixture("gotostub", false) else { return };
    let tool = f.config.join("sdkmanager");
    std::fs::write(&tool, "#!/bin/sh\necho 'Failed to find package' >&2\nexit 1\n").unwrap();
    std::process::Command::new("chmod").arg("+x").arg(&tool).status().unwrap();
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_SDKMANAGER", &tool) };
    let mut h = f.harness();
    goto_at(&mut h, &tracker, "requestLocationUpdates(provider", 1);
    wait(&mut h, "the stub", |a| a.tabs[a.active].path.to_string_lossy().ends_with("(no source)"));
    steps(&mut h, 3);
    let t = tab(&h);
    assert!(t.readonly);
    assert!(t.text.contains("no source"), "says why");
    assert!(
        t.text[t.cursor..].starts_with("requestLocationUpdates(String p0, long p1, float p2, LocationListener p3)"),
        "{}",
        &t.text[t.cursor..]
    );
    assert!(h.state().status.contains("Failed to find package"), "{}", h.state().status);
}

#[test]
fn e2e_goto_downloads_a_librarys_sources_jar_once_then_uses_the_cache() {
    let f = Fixture::create("gotomaven", false);
    let home = f.config.join("gradle-home");
    let java = "package demo.geo;\n\npublic class Locator {\n    public void locate(String name, long timeout) {}\n    public void locate(String name, Object tag) {}\n}\n";
    let Some(classes) = crate::classfile::tests::javac(&f.config.join("javac"), &[("demo/geo/Locator.java", java)]) else {
        panic!("javac is needed for the library tests (install a JDK)");
    };
    let zip = |path: &Path, files: &[(String, Vec<u8>)]| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (n, b) in files {
            z.start_file(n.as_str(), zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut z, b).unwrap();
        }
        z.finish().unwrap();
    };
    // the Gradle cache has the classes only; the project's repository has the sources jar
    zip(&home.join("caches/modules-2/files-2.1/demo.lib/geo/1.0/aaa/geo-1.0.jar"), &classes);
    let repo = f.config.join("repo");
    zip(
        &repo.join("demo/lib/geo/1.0/geo-1.0-sources.jar"),
        &[("demo/geo/Locator.java".into(), java.as_bytes().to_vec())],
    );
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe {
        std::env::set_var("DROID_LITE_GRADLE_HOME", &home);
        std::env::set_var("DROID_LITE_MAVEN_REPOS", format!("file://{}", repo.display()));
    }
    std::fs::create_dir_all(f.path("gradle")).unwrap();
    std::fs::write(
        f.path("gradle/libs.versions.toml"),
        "[libraries]\ndemo-geo = { module = \"demo.lib:geo\", version = \"1.0\" }\n",
    )
    .unwrap();
    let file = f.path("app/src/main/java/com/demo/loc/Find.kt");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(
        &file,
        "package com.demo.loc\n\nimport demo.geo.Locator\n\nfun find(l: Locator) {\n    l.locate(\"home\", 5L)\n}\n",
    )
    .unwrap();
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "locate(", 1);
    assert!(h.state().status.starts_with("Downloading demo.lib:geo:1.0 sources"), "{}", h.state().status);
    wait(&mut h, "downloaded and opened", |a| {
        a.tabs[a.active].path.to_string_lossy().ends_with("geo-1.0-sources.jar!/demo/geo/Locator.java")
    });
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("locate(String name, long timeout)"), "the long overload");
    assert!(tab(&h).readonly);
    let cached = f.config.join("sources/demo.lib/geo/1.0/geo-1.0-sources.jar");
    assert!(cached.is_file(), "kept in the sources cache");
    // again, with the repository gone: straight from the cache
    std::fs::remove_dir_all(&repo).unwrap();
    goto_at(&mut h, &file, "locate(", 1);
    assert!(tab(&h).path.to_string_lossy().ends_with("geo-1.0-sources.jar!/demo/geo/Locator.java"));
    assert_eq!(h.state().fetches.started, 1);
}

/// A fixture whose library `demo.lib:geo:1.0` has the classes compiled from `java` in the Gradle
/// cache (no sources), and a repository folder holding `sources` as its sources jar (None: no
/// sources jar there). Returns the fixture and the Kotlin file `kt` written at Find.kt.
fn maven_fixture(name: &str, java: &[(&str, &str)], sources: Option<&[(&str, &str)]>, kt: &str) -> Option<(Fixture, PathBuf)> {
    maven_fixture_with(name, java, sources, kt, false, None)
}

/// [`maven_fixture`], the classes in an `.aar` (`aar`), and `cached` already in the sources cache.
fn maven_fixture_with(
    name: &str,
    java: &[(&str, &str)],
    sources: Option<&[(&str, &str)]>,
    kt: &str,
    aar: bool,
    cached: Option<&[(&str, &str)]>,
) -> Option<(Fixture, PathBuf)> {
    let f = Fixture::create(name, false);
    let home = f.config.join("gradle-home");
    let Some(classes) = crate::classfile::tests::javac(&f.config.join("javac"), java) else {
        panic!("javac is needed for the library tests (install a JDK)");
    };
    let zip = |path: &Path, files: &[(String, Vec<u8>)]| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (n, b) in files {
            z.start_file(n.as_str(), zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut z, b).unwrap();
        }
        z.finish().unwrap();
    };
    let art = home.join("caches/modules-2/files-2.1/demo.lib/geo/1.0/aaa");
    if aar {
        let mut inner = Vec::new();
        {
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(&mut inner));
            for (n, b) in &classes {
                z.start_file(n.as_str(), zip::write::SimpleFileOptions::default()).unwrap();
                std::io::Write::write_all(&mut z, b).unwrap();
            }
            z.finish().unwrap();
        }
        zip(&art.join("geo-1.0.aar"), &[("classes.jar".into(), inner), ("AndroidManifest.xml".into(), b"<manifest/>".to_vec())]);
    } else {
        zip(&art.join("geo-1.0.jar"), &classes);
    }
    if let Some(c) = cached {
        let files: Vec<(String, Vec<u8>)> = c.iter().map(|(n, t)| (n.to_string(), t.as_bytes().to_vec())).collect();
        zip(&f.config.join("sources/demo.lib/geo/1.0/geo-1.0-sources.jar"), &files);
    }
    let repo = f.config.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    if let Some(src) = sources {
        let files: Vec<(String, Vec<u8>)> = src.iter().map(|(n, t)| (n.to_string(), t.as_bytes().to_vec())).collect();
        zip(&repo.join("demo/lib/geo/1.0/geo-1.0-sources.jar"), &files);
    }
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe {
        std::env::set_var("DROID_LITE_GRADLE_HOME", &home);
        std::env::set_var("DROID_LITE_MAVEN_REPOS", format!("file://{}", repo.display()));
    }
    std::fs::create_dir_all(f.path("gradle")).unwrap();
    std::fs::write(f.path("gradle/libs.versions.toml"), "[libraries]\ndemo-geo = { module = \"demo.lib:geo\", version = \"1.0\" }\n").unwrap();
    let file = f.path("app/src/main/java/com/demo/loc/Find.kt");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, kt).unwrap();
    Some((f, file))
}

const GEO_JAVA: &str = "package demo.geo;\n\npublic class Locator extends Base {\n    public void locate(String name, long timeout) {}\n    protected void secret() {}\n    public static class Spot {\n        public void pin(int level) {}\n    }\n}\n";
const GEO_BASE: &str = "package demo.geo;\n\npublic class Base {\n    public void reset(boolean hard) {}\n}\n";

/// A Kotlin file facade as javac can make it: a class named `…Kt` with a static method.
const GEO_FACADE: &str = "package demo.geo;\n\npublic final class LocateKt {\n    public static int locateAll(int level) { return level; }\n    public static int locateEverything(int level) { return level; }\n}\n";

const SEEN_MODEL_KT: &str = "package com.demo.data\n\nprivate val background = 1\nclass Visit(val to: String) {\n    fun Test() {}\n}\nobject Consts {\n    const val MAX = 3\n    const val MIN = 1\n}\nclass Vm {\n    companion object {\n        const val LIMIT = 4\n    }\n}\nenum class Color { RED, GREEN }\nopen class Base {\n    val inherited = 1\n    fun refresh() {}\n}\nclass Merger {\n    infix fun merge(o: Merger) = this\n}\nclass Holder {\n    annotation class Marker\n}\nobject Actions : Base()\nclass Box2 {\n    val inside = 1\n}\nfun shown(x: Int) = x\nprivate class Secret\nprivate typealias Alias2 = Int\n";
const SEEN_USE_KT: &str = "package com.demo.ui\n\nimport com.demo.data.Consts.MAX\nimport com.demo.data.Vm.Companion.LIMIT\nimport com.demo.data.Color.RED\nimport com.demo.data.Base\nimport com.demo.data.Box2\nimport com.demo.data.Visit\nimport com.demo.data.Merger\nimport com.demo.data.Holder.Marker\nimport com.demo.data.Actions.refresh\nimport com.demo.data.shown\nimport kotlin.test.Test\n\n/** The [background] here. */\nprivate fun local() = 2\n\n@Test\nfun use() {\n    val p = \"a\" to \"b\"\n    val q = Outside.background(1)\n    val m = MAX + LIMIT + local()\n    val c = RED\n    val v = Visit(to = \"x\")\n    val w = with(Box2()) { inside }\n    shown(1)\n}\n\n@Marker\nclass Sub : Base() {\n    fun f() = inherited\n    fun show() = later { refresh() }\n}\n\nfun both(a: Merger, b: Merger) = a merge b\n";
const SEEN_STAR_KT: &str = "package com.demo.ui\n\nimport com.demo.data.Color.*\n\nfun star() = GREEN.ordinal\n";

/// Go to declaration in `file` at `needle`: the file and the text at the cursor it ends on.
fn jump(h: &mut Harness<'static, App>, file: &Path, needle: &str) -> (PathBuf, String) {
    goto_at(h, file, needle, 0);
    let t = tab(h);
    (t.path.clone(), t.text[t.cursor..].chars().take(24).collect())
}

/// A project declaration that the use cannot see is not a guess for its name: a private one of
/// another file, and a member of another file's class as `@Name` or on an import line into a
/// library's package. One case for each rule.
#[test]
fn e2e_goto_by_name_skips_project_declarations_the_use_cannot_see() {
    let f = Fixture::create("gotoseen", false);
    let model = f.path("app/src/main/java/com/demo/data/Model.kt");
    std::fs::write(&model, SEEN_MODEL_KT).unwrap();
    let file = f.path("app/src/main/java/com/demo/ui/Use.kt");
    std::fs::write(&file, SEEN_USE_KT).unwrap();
    let mut h = f.harness();
    wait(&mut h, "indexed", |a| !a.index.read().definitions("inside", &file).is_empty());
    for (needle, why) in [("Test\nfun", "a member fun `Test` of Visit, used as an annotation"),
        ("background(1)", "a private val of another file"),
        ("Test\n\n/**", "a member fun `Test` of Visit, on an import line that names kotlin.test.Test")] {
        let (path, at) = jump(&mut h, &file, needle);
        assert_eq!(path, file, "{why}: opened {at:?}");
        assert!(h.state().status.starts_with("No declaration found"), "{why}: {}", h.state().status);
    }
}

/// What the same rule must still open: the declarations a use sees by an import (whole name, a
/// companion, an enum entry, a star import of an enum, a Java static import and star import), in
/// its own file, through a subclass (also in an unknown function's lambda), in `with`, an infix
/// member fun, an imported nested annotation class, a member an imported object inherits, a middle
/// name of an import, a project constructor's parameter by a named argument, a private one named
/// in a comment, and a Kotlin top-level private class from a Java file of its package (the JVM makes
/// it package-private; a Java file of another package, and a private typealias, still skip it).
/// (Kotlin has no star import from an object.)
#[test]
fn e2e_goto_by_name_still_opens_what_the_use_can_see() {
    let f = Fixture::create("gotoseenok", false);
    let model = f.path("app/src/main/java/com/demo/data/Model.kt");
    std::fs::write(&model, SEEN_MODEL_KT).unwrap();
    let file = f.path("app/src/main/java/com/demo/ui/Use.kt");
    std::fs::write(&file, SEEN_USE_KT).unwrap();
    let star = f.path("app/src/main/java/com/demo/ui/Star.kt");
    std::fs::write(&star, SEEN_STAR_KT).unwrap();
    let jconsts = f.path("app/src/main/java/com/demo/data/JConsts.java");
    std::fs::write(&jconsts, "package com.demo.data;\n\npublic class JConsts {\n    public static final int LIMIT_J = 1;\n    public static final int BLUE_J = 2;\n    Secret hidden;\n    Alias2 a2;\n}\n").unwrap();
    let juse = f.path("app/src/main/java/com/demo/ui/JUse.java");
    std::fs::write(&juse, "package com.demo.ui;\n\nimport static com.demo.data.JConsts.LIMIT_J;\nimport static com.demo.data.JConsts.*;\n\nclass JUse {\n    int a = LIMIT_J;\n    int b = BLUE_J;\n    Secret s;\n}\n").unwrap();
    let mut h = f.harness();
    wait(&mut h, "indexed", |a| !a.index.read().definitions("BLUE_J", &juse).is_empty());
    for (from, needle, to, start) in [
        (&file, "MAX +", &model, "MAX = 3"),
        (&file, "LIMIT +", &model, "LIMIT = 4"),
        (&file, "RED\n    val v", &model, "RED, GREEN"),
        (&file, "local()\n", &file, "local() = 2"),
        (&file, "to = \"x\"", &model, "to: String"),
        (&file, "inside }", &model, "inside = 1"),
        (&file, "inherited\n", &model, "inherited = 1"),
        (&file, "shown(1)", &model, "shown(x: Int)"),
        (&file, "refresh() }", &model, "refresh() {}"),
        (&file, "merge b", &model, "merge(o: Merger)"),
        (&file, "Marker\nclass Sub", &model, "Marker\n"),
        (&file, "refresh\nimport", &model, "refresh() {}"),
        (&file, "Companion.LIMIT", &model, "object"),
        (&file, "background] here", &model, "background = 1"),
        (&star, "GREEN.", &model, "GREEN }"),
        (&juse, "LIMIT_J;\n    int b", &jconsts, "LIMIT_J = 1"),
        (&juse, "BLUE_J;\n    Secret", &jconsts, "BLUE_J = 2"),
        (&jconsts, "Secret hidden", &model, "Secret\n"),
    ] {
        let (path, at) = jump(&mut h, from, needle);
        assert!(path == *to && at.starts_with(start), "{needle:?}: {} {at:?} / {}", path.display(), h.state().status);
    }
    for (from, needle, why) in [(&juse, "Secret s;", "a Kotlin private class of another package"),
        (&jconsts, "Alias2 a2", "a Kotlin private typealias: no JVM class")] {
        let (path, at) = jump(&mut h, from, needle);
        assert_eq!(path, *from, "{why}: opened {at:?}");
        assert!(h.state().status.starts_with("No declaration found"), "{why}: {}", h.state().status);
    }
}

/// A class of a package every Kotlin file imports (`kotlin`) opens its stub without an import line.
#[test]
fn e2e_goto_by_name_counts_kotlins_default_imports() {
    let kt = "package com.demo.loc\n\nfun three() = Triple(1, 2, 3)\n";
    let java = [("kotlin/Triple.java", "package kotlin;\n\npublic final class Triple {\n    public Triple(Object a, Object b, Object c) {}\n}\n")];
    let Some((f, file)) = maven_fixture("gotodefault", &java, None, kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "Triple(1", 0);
    let p = tab(&h).path.to_string_lossy().to_string();
    assert!(p.ends_with("geo-1.0.jar!/kotlin/Triple.java (no source)"), "{p} / {}", h.state().status);
}

#[test]
fn e2e_goto_by_name_into_a_library_without_sources_opens_its_class_file_stub_when_imported() {
    let kt = "package com.demo.loc\n\nimport demo.geo.Locator\nimport demo.geo.locateAll\nimport demo.geo.locateEverything\n\nfun find(l: Locator) {\n    locateAll(1)\n    locateEverything(3)\n    l.locate(\"a\", 1L)\n}\n";
    let java = [("demo/geo/Locator.java", GEO_JAVA), ("demo/geo/Base.java", GEO_BASE), ("demo/geo/LocateKt.java", GEO_FACADE)];
    let Some((f, file)) = maven_fixture("gotostub", &java, None, kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    // a top-level function: the stub of its file facade, at the function
    goto_at(&mut h, &file, "locateAll(1", 0);
    let p = tab(&h).path.to_string_lossy().to_string();
    assert!(p.ends_with("geo-1.0.jar!/demo/geo/LocateKt.java (no source)"), "{p} / {}", h.state().status);
    assert!(tab(&h).readonly);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("locateAll("), "{}", &tab(&h).text[tab(&h).cursor..]);
    assert_eq!(h.state().fetches.started, 0, "no download from a name guess");
    // another function of that facade: the open stub is reused, and its offsets fit its text
    let tabs = h.state().tabs.len();
    goto_at(&mut h, &file, "locateEverything(3", 0);
    assert_eq!(h.state().tabs.len(), tabs, "the stub tab is reused");
    assert!(tab(&h).path.to_string_lossy().ends_with("LocateKt.java (no source)"), "{}", h.state().status);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("locateEverything("), "{}", &tab(&h).text[tab(&h).cursor..]);
    // a class named in the file: its stub
    goto_at(&mut h, &file, "Locator) {", 0);
    let p = tab(&h).path.to_string_lossy().to_string();
    assert!(p.ends_with("geo-1.0.jar!/demo/geo/Locator.java (no source)"), "{p} / {}", h.state().status);
    // a call into that class, its sources not in the repository: the call's stub is the same
    // text, so the open tab is reused at the call's method
    let tabs = h.state().tabs.len();
    goto_at(&mut h, &file, "locate(\"a\"", 0);
    wait(&mut h, "the call's stub at its method", |a| {
        let t = &a.tabs[a.active];
        t.path.to_string_lossy().ends_with("Locator.java (no source)") && t.text[t.cursor..].starts_with("locate(String")
    });
    assert_eq!(h.state().tabs.len(), tabs, "one stub tab for the class");
    // not imported, other package: the name guess opens nothing
    let other = f.path("app/src/main/java/com/demo/loc/Other.kt");
    std::fs::write(&other, "package com.demo.loc\n\nfun other() {\n    locateAll(2)\n}\n").unwrap();
    let tabs = h.state().tabs.len();
    goto_at(&mut h, &other, "locateAll(2", 0);
    assert_eq!(h.state().tabs.len(), tabs + 1, "only the file itself opened");
    assert!(tab(&h).path == other && h.state().status.contains("no sources downloaded"), "{}", h.state().status);
}

#[test]
fn e2e_goto_by_name_finds_a_function_facade_inside_an_aar() {
    let kt = "package com.demo.loc\n\nimport demo.geo.*\n\nfun find() {\n    locateAll(1)\n}\n";
    let java = [("demo/geo/LocateKt.java", GEO_FACADE)];
    let Some((f, file)) = maven_fixture_with("gotostubaar", &java, None, kt, true, None) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "locateAll(1", 0);
    let p = tab(&h).path.to_string_lossy().to_string();
    assert!(p.ends_with("geo-1.0.aar!/demo/geo/LocateKt.java (no source)"), "{p} / {}", h.state().status);
}

#[test]
fn e2e_goto_follows_nested_classes_and_supertypes_into_a_downloaded_sources_jar() {
    let kt = "package com.demo.loc\n\nimport demo.geo.Locator\n\nfun find(l: Locator, s: Locator.Spot) {\n    s.pin(2)\n    l.reset(true)\n}\n";
    let java = [("demo/geo/Locator.java", GEO_JAVA), ("demo/geo/Base.java", GEO_BASE)];
    let Some((f, file)) = maven_fixture("gotonested", &java, Some(&java), kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    // Locator.Spot: the nested class in Locator.java, after one download
    goto_at(&mut h, &file, "pin(", 1);
    wait(&mut h, "opened", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo/Locator.java"));
    wait(&mut h, "the source read", |a| !a.lib_reading());
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("pin(int level)"), "{}", h.state().status);
    // reset is declared in Base, Locator's superclass: found there
    goto_at(&mut h, &file, "reset(", 1);
    wait(&mut h, "Base.java", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo/Base.java"));
    wait(&mut h, "the source read", |a| !a.lib_reading());
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("reset(boolean hard)"));
    assert_eq!(h.state().fetches.started, 1, "one jar for both");
}

#[test]
fn e2e_goto_never_downloads_twice_when_the_jar_lacks_the_class_or_the_download_failed() {
    let kt = "package com.demo.loc\n\nimport demo.geo.Locator\n\nfun find(l: Locator) {\n    l.locate(\"home\", 5L)\n}\n";
    let java = [("demo/geo/Locator.java", GEO_JAVA), ("demo/geo/Base.java", GEO_BASE)];
    // the repository's sources jar holds only Base: Locator is not in it
    let Some((f, file)) = maven_fixture("gotonoclass", &java, Some(&[("demo/geo/Base.java", GEO_BASE)]), kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    // two jumps while the download runs: one download
    goto_at(&mut h, &file, "locate(", 1);
    h.state_mut().goto_definition();
    wait(&mut h, "the stub", |a| a.tabs[a.active].path.to_string_lossy().ends_with("(no source)"));
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("locate(String p0, long p1)"));
    assert!(h.state().status.contains("has no source of Locator"), "{}", h.state().status);
    // again: the stub at once, no second download
    goto_at(&mut h, &file, "locate(", 1);
    assert!(tab(&h).path.to_string_lossy().ends_with("(no source)"));
    assert_eq!(h.state().fetches.started, 1);
    drop(h);
    drop(f); // its test lock, which the next fixture takes
    // a repository without the jar: the download fails once and is not tried again at once
    let Some((f, file)) = maven_fixture("gotofailed", &java, None, kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "locate(", 1);
    wait(&mut h, "the stub", |a| a.tabs[a.active].path.to_string_lossy().ends_with("(no source)"));
    goto_at(&mut h, &file, "locate(", 1);
    assert!(tab(&h).path.to_string_lossy().ends_with("(no source)"));
    assert!(h.state().status.contains("could not be downloaded"), "{}", h.state().status);
    assert_eq!(h.state().fetches.started, 1);
    assert!(tab(&h).text.contains("protected void secret()"), "protected members are in the stub");
    // the repository said it has no such jar: the next session does not ask it again
    drop(h);
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "locate(", 1);
    wait(&mut h, "the stub", |a| a.tabs[a.active].path.to_string_lossy().ends_with("(no source)"));
    assert_eq!(h.state().fetches.started, 0, "remembered across sessions");
}

#[test]
fn e2e_goto_walks_every_supertype_breadth_first_and_falls_back_to_library_functions() {
    // A -> B -> C -> D -> E, and E implements J (its second supertype), which declares ping
    let src = [
        ("demo/geo/A.java", "package demo.geo;\n\npublic class A extends B {}\n"),
        ("demo/geo/B.java", "package demo.geo;\n\npublic class B extends C {}\n"),
        ("demo/geo/C.java", "package demo.geo;\n\npublic class C extends D {}\n"),
        ("demo/geo/D.java", "package demo.geo;\n\npublic class D extends E {}\n"),
        ("demo/geo/E.java", "package demo.geo;\n\npublic class E implements I, J {}\n"),
        ("demo/geo/I.java", "package demo.geo;\n\npublic interface I {}\n"),
        ("demo/geo/J.java", "package demo.geo;\n\npublic interface J {\n    default void ping(int times) {}\n}\n"),
        ("demo/geo/GeoKt.java", "package demo.geo;\n\npublic final class GeoKt {\n    public static void spin(A a) {}\n}\n"),
    ];
    let kt = "package com.demo.loc\n\nimport demo.geo.A\n\nfun spin() {}\n\nfun find(a: A) {\n    a.ping(3)\n    a.spin()\n}\n";
    let Some((f, file)) = maven_fixture("gotosupers", &src, Some(&src), kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "ping(", 1);
    wait(&mut h, "J.java", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo/J.java"));
    wait(&mut h, "the lookup", |a| !a.lib_reading());
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("ping(int times)"), "5 classes up, the second supertype");
    // not a member anywhere: the library's top-level spin (GeoKt), never the project's spin()
    goto_at(&mut h, &file, "spin()\n}", 1);
    let project_spin = tab(&h).text.find("fun spin()").unwrap() + 4;
    assert!(tab(&h).path != file || tab(&h).cursor != project_spin, "not the project's same-named function");
    // GeoKt ships without sources here: the status names the library function
    assert!(h.state().status.contains("`spin`") && h.state().status.contains("demo.geo"), "{}", h.state().status);
}

const THING: (&str, &str) = ("demo/geo/Thing.java", "package demo.geo;\n\npublic class Thing {}\n");
const PARENT: (&str, &str) = ("demo/geo/Parent.java", "package demo.geo;\n\npublic class Parent {\n    public void foo(Thing t, String s) {}\n}\n");

#[test]
fn e2e_goto_a_loose_overload_nearby_does_not_hide_the_exact_one_further_up() {
    // Child declares foo(Integer, String); the call foo(thing, "x") is Parent's foo(Thing, String)
    let child = ("demo/geo/Child.java", "package demo.geo;\n\npublic class Child extends Parent {\n    public void foo(Integer a, String s) {}\n}\n");
    let src = [THING, PARENT, child];
    let kt = "package com.demo.loc\n\nimport demo.geo.Child\nimport demo.geo.Thing\n\nfun f(c: Child, t: Thing) {\n    c.foo(t, \"x\")\n}\n";
    let Some((f, file)) = maven_fixture("gotoloose", &src, Some(&src), kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "foo(", 1);
    wait(&mut h, "Parent.java", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo/Parent.java"));
    wait(&mut h, "the lookup", |a| !a.lib_reading());
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("foo(Thing t, String s)"));
}

#[test]
fn e2e_goto_an_extension_by_its_receiver_and_a_stub_from_an_aar() {
    let other = ("demo/geo/Other.java", "package demo.geo;\n\npublic class Other {}\n");
    let ext_kt = ("demo/geo/Ext.kt", "package demo.geo\n\nfun Other.spin(n: Int) {}\nfun Locator.spin(n: Int) {}\n");
    let ext_java = ("demo/geo/ExtKt.java", "package demo.geo;\n\npublic final class ExtKt {\n    public static void spin(Other o, int n) {}\n    public static void spin(Locator l, int n) {}\n}\n");
    let java = [("demo/geo/Locator.java", GEO_JAVA), ("demo/geo/Base.java", GEO_BASE), other, ext_java];
    let src = [("demo/geo/Locator.java", GEO_JAVA), ("demo/geo/Base.java", GEO_BASE), other, ext_kt];
    let kt = "package com.demo.loc\n\nimport demo.geo.Locator\n\nfun find(l: Locator) {\n    l.spin(2)\n}\n";
    let Some((f, file)) = maven_fixture("gotoext", &java, Some(&src), kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "spin(", 1);
    wait(&mut h, "Ext.kt", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo/Ext.kt"));
    wait(&mut h, "the lookup", |a| !a.lib_reading());
    steps(&mut h, 3);
    assert!(tab(&h).text[..tab(&h).cursor].ends_with("fun Locator."), "Locator's spin, not Other's");
    drop(h);
    drop(f);
    // an .aar library without sources anywhere: the stub from its classes.jar
    let kt = "package com.demo.loc\n\nimport demo.geo.Locator\n\nfun find(l: Locator) {\n    l.locate(\"home\", 5L)\n}\n";
    let java = [("demo/geo/Locator.java", GEO_JAVA), ("demo/geo/Base.java", GEO_BASE)];
    let Some((f, file)) = maven_fixture_with("gotoaar", &java, None, kt, true, None) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "locate(", 1);
    wait(&mut h, "the stub", |a| a.tabs[a.active].path.to_string_lossy().ends_with("(no source)"));
    steps(&mut h, 3);
    assert!(tab(&h).path.to_string_lossy().contains("geo-1.0.aar!/"));
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("locate(String p0, long p1)"));
}

#[test]
fn e2e_goto_a_javax_library_class_is_looked_up_in_the_libraries_not_only_the_sdk() {
    let scope = ("javax/geo/Scope.java", "package javax.geo;\n\npublic class Scope {\n    public void enter(int level) {}\n}\n");
    let kt = "package com.demo.loc\n\nimport javax.geo.Scope\n\nfun f(s: Scope) {\n    s.enter(1)\n}\n";
    let Some((f, file)) = maven_fixture("gotojavax", &[scope], Some(&[scope]), kt) else { return };
    let sdk = f.config.join("sdk");
    if !fake_sdk(&sdk, true) {
        return;
    }
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_ANDROID_SDK", &sdk) };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "enter(", 1);
    wait(&mut h, "Scope.java", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/javax/geo/Scope.java"));
    wait(&mut h, "the lookup", |a| !a.lib_reading());
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("enter(int level)"));
}

/// Two libraries: `demo.lib:base` (its classes and their sources in the Gradle cache) holding the
/// classes of `java` whose path starts with one of `in_base`, and `demo.lib:geo` (classes only;
/// its sources jar, of the rest, in the repository folder). Returns the fixture and Find.kt.
fn two_lib_fixture(name: &str, java: &[(&str, &str)], in_base: &[&str], kt: &str) -> Option<(Fixture, PathBuf)> {
    two_lib_fixture_with_sources(name, java, java, in_base, kt)
}

fn two_lib_fixture_with_sources(
    name: &str, java: &[(&str, &str)], sources: &[(&str, &str)], in_base: &[&str], kt: &str,
) -> Option<(Fixture, PathBuf)> {
    let f = Fixture::create(name, false);
    let home = f.config.join("gradle-home");
    let Some(classes) = crate::classfile::tests::javac(&f.config.join("javac"), java) else {
        panic!("javac is needed for the library tests (install a JDK)");
    };
    let zip = |path: &Path, files: &[(String, Vec<u8>)]| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (n, b) in files {
            z.start_file(n.as_str(), zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut z, b).unwrap();
        }
        z.finish().unwrap();
    };
    let base = |n: &str| in_base.iter().any(|b| n.starts_with(b));
    let (b, g): (Vec<_>, Vec<_>) = classes.into_iter().partition(|(n, _)| base(n));
    let cache = home.join("caches/modules-2/files-2.1/demo.lib");
    zip(&cache.join("base/1.0/aaa/base-1.0.jar"), &b);
    let src = |want: bool| -> Vec<(String, Vec<u8>)> {
        sources.iter()
            .filter(|(n, _)| base(n) == want)
            .map(|(n, t)| (n.to_string(), t.as_bytes().to_vec()))
            .collect()
    };
    zip(&cache.join("base/1.0/bbb/base-1.0-sources.jar"), &src(true));
    zip(&cache.join("geo/1.0/ccc/geo-1.0.jar"), &g);
    let repo = f.config.join("repo");
    zip(&repo.join("demo/lib/geo/1.0/geo-1.0-sources.jar"), &src(false));
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe {
        std::env::set_var("DROID_LITE_GRADLE_HOME", &home);
        std::env::set_var("DROID_LITE_MAVEN_REPOS", format!("file://{}", repo.display()));
    }
    std::fs::create_dir_all(f.path("gradle")).unwrap();
    std::fs::write(
        f.path("gradle/libs.versions.toml"),
        "[libraries]\ndemo-geo = { module = \"demo.lib:geo\", version = \"1.0\" }\ndemo-base = { module = \"demo.lib:base\", version = \"1.0\" }\n",
    )
    .unwrap();
    let file = f.path("app/src/main/java/com/demo/loc/Find.kt");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, kt).unwrap();
    Some((f, file))
}

#[test]
fn e2e_goto_fetches_a_nearer_class_without_source_before_taking_a_farther_match() {
    // Child (geo: sources only in the repository) overrides Parent's foo (base: sources here)
    let child = ("demo/geo/Child.java", "package demo.geo;\n\npublic class Child extends Parent {\n    @Override public void foo(Thing t, String s) {}\n}\n");
    let java = [THING, PARENT, child];
    let kt = "package com.demo.loc\n\nimport demo.geo.Child\nimport demo.geo.Thing\n\nfun f(c: Child, t: Thing) {\n    c.foo(t, \"x\")\n}\n";
    let Some((f, file)) = two_lib_fixture("gotonearer", &java, &["demo/geo/Thing", "demo/geo/Parent"], kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 2);
    goto_at(&mut h, &file, "foo(", 1);
    wait(&mut h, "Child.java", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo/Child.java"));
    wait(&mut h, "the lookup", |a| !a.lib_reading());
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("foo(Thing t, String s)"));
    assert_eq!(h.state().fetches.started, 1);
}

#[test]
fn e2e_goto_fetches_a_supertype_without_source_at_the_level_of_the_match() {
    // Child extends Parent implements Iface: Child and Parent in base (sources here), Iface in geo
    // (sources only in the repository). Iface is as near as Parent's foo: it is fetched first.
    let iface = ("demo/geo/Iface.java", "package demo.geo;\n\npublic interface Iface {\n    default void foo(Thing t, String s) {}\n}\n");
    let child = ("demo/geo/Child.java", "package demo.geo;\n\npublic class Child extends Parent implements Iface {}\n");
    let java = [THING, PARENT, iface, child];
    let kt = "package com.demo.loc\n\nimport demo.geo.Child\nimport demo.geo.Thing\n\nfun f(c: Child, t: Thing) {\n    c.foo(t, \"x\")\n}\n";
    let Some((f, file)) = two_lib_fixture("gotolevel", &java, &["demo/geo/Thing", "demo/geo/Parent", "demo/geo/Child"], kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 2);
    goto_at(&mut h, &file, "foo(", 1);
    wait(&mut h, "fetched", |a| a.fetches.started == 1 && a.fetches.ended.len() == 1);
    wait(&mut h, "the lookup", |a| !a.lib_reading());
    steps(&mut h, 3);
    assert_eq!(h.state().fetches.started, 1, "Iface's source was fetched before deciding");
}

#[test]
fn e2e_goto_an_extension_whose_library_sources_must_be_downloaded() {
    // Locator and Base in base (sources here); the extension in geo (sources only in the repo)
    let ext_java = ("demo/geo/ExtKt.java", "package demo.geo;\n\npublic final class ExtKt {\n    public static void spin(Locator l, int n) {}\n}\n");
    let java = [("demo/geo/Locator.java", GEO_JAVA), ("demo/geo/Base.java", GEO_BASE), ext_java];
    let Some((f, file)) = two_lib_fixture(
        "gotoextfetch",
        &java,
        &["demo/geo/Locator", "demo/geo/Base"],
        "package com.demo.loc\n\nimport demo.geo.Locator\n\nfun find(l: Locator) {\n    l.spin(2)\n}\n",
    ) else {
        return;
    };
    // the repository's geo sources jar holds the Kotlin file, not the Java facade
    let repo = f.config.join("repo/demo/lib/geo/1.0/geo-1.0-sources.jar");
    {
        let mut z = zip::ZipWriter::new(std::fs::File::create(&repo).unwrap());
        z.start_file("demo/geo/Ext.kt", zip::write::SimpleFileOptions::default()).unwrap();
        std::io::Write::write_all(&mut z, b"package demo.geo\n\nfun Locator.spin(n: Int) {}\n").unwrap();
        z.finish().unwrap();
    }
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 2);
    goto_at(&mut h, &file, "spin(", 1);
    wait(&mut h, "Ext.kt", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo/Ext.kt"));
    wait(&mut h, "the lookup", |a| !a.lib_reading());
    steps(&mut h, 3);
    assert!(tab(&h).text[..tab(&h).cursor].ends_with("fun Locator."));
    assert_eq!(h.state().fetches.started, 1);
}

#[test]
fn e2e_goto_weighs_the_whole_hierarchy_and_java_twins_and_trusts_an_existing_sources_folder() {
    // Child declares foo(Object), Parent foo(String): javac takes Parent's for foo("x")
    let parent = ("demo/geo/Parent.java", "package demo.geo;\n\npublic class Parent {\n    public void foo(String s) {}\n}\n");
    let child = ("demo/geo/Child.java", "package demo.geo;\n\npublic class Child extends Parent {\n    public void foo(Object o) {}\n}\n");
    let kt = "package com.demo.loc\n\nimport demo.geo.Child\n\nfun f(c: Child) {\n    c.foo(\"x\")\n}\n";
    let Some((f, file)) = maven_fixture("gotowhole", &[parent, child], Some(&[parent, child]), kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "foo(", 1);
    wait(&mut h, "Parent.java", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo/Parent.java"));
    wait(&mut h, "the lookup", |a| !a.lib_reading());
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("foo(String s)"));
    drop(h);
    drop(f);
    // a Kotlin type with a Java twin: StringBuilder.append goes to the Java member
    let Some((f, sdk, tracker)) = sdk_fixture("gototwin", true) else { return };
    let sb = sdk.join("sources/android-34/java/lang/StringBuilder.java");
    std::fs::create_dir_all(sb.parent().unwrap()).unwrap();
    std::fs::write(&sb, "package java.lang;\n\npublic final class StringBuilder {\n    public StringBuilder append(long l) { return this; }\n    public StringBuilder append(int i) { return this; }\n}\n").unwrap();
    std::fs::write(&tracker, TRACKER_KT.replace("    fun trim() {}", "    fun build() {\n        val sb = StringBuilder()\n        sb.append(1)\n    }")).unwrap();
    let mut h = f.harness();
    goto_at(&mut h, &tracker, "append(1)", 1);
    wait(&mut h, "StringBuilder.java", |a| a.tabs[a.active].path == sb);
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("append(int i)"), "{}", h.state().status);
    drop(h);
    drop(f);
    // the SDK's sources folder is there but lacks the class: no download, the stub
    let Some((f, sdk, tracker)) = sdk_fixture("gotonorefetch", true) else { return };
    std::fs::remove_file(sdk.join("sources/android-34/android/location/LocationManager.java")).unwrap();
    let mut h = f.harness();
    goto_at(&mut h, &tracker, "requestLocationUpdates(provider", 1);
    wait(&mut h, "the stub", |a| a.tabs[a.active].path.to_string_lossy().ends_with("(no source)"));
    assert_eq!(h.state().fetches.started, 0, "the sources are installed: no sdkmanager run");
}

#[test]
fn e2e_goto_inherited_library_members_imported_kotlin_names_and_sibling_arguments() {
    let Some((f, sdk, _tracker)) = sdk_fixture("gotoinherit", true) else { return };
    // LocationManager gains listen(Context); Service is a Context too
    let lm = sdk.join("sources/android-34/android/location/LocationManager.java");
    std::fs::write(&lm, LM_JAVA.replace("    public java.util.List<String> getAllProviders() { return null; }", "    public java.util.List<String> getAllProviders() { return null; }\n    public void listen(android.content.Context c) {}")).unwrap();
    let svc = sdk.join("sources/android-34/android/app/Service.java");
    std::fs::write(&svc, "package android.app;\n\nimport android.content.Context;\n\npublic class Service extends Context {}\n").unwrap();
    let file = f.path("app/src/main/java/com/demo/loc/Mine.kt");
    std::fs::write(
        &file,
        "package com.demo.loc\n\nimport android.app.Activity\nimport android.app.Service\nimport android.location.LocationListener\nimport android.location.LocationManager\n\nclass MyManager : LocationManager() {\n    fun go(l: LocationListener) {\n        requestLocationUpdates(\"gps\", 0, 0f, l)\n    }\n}\n\nfun LocationManager.mine() {}\n\nfun use(m: MyManager, l: LocationListener, act: Activity, svc: Service, lm: LocationManager) {\n    m.requestLocationUpdates(\"gps\", 0, 0f, l)\n    m.mine()\n    lm.listen(act)\n    lm.listen(svc)\n}\n",
    )
    .unwrap();
    let mut h = f.harness();
    // through a project subclass: LocationManager's, not Tracker's requestLocationUpdates()
    goto_at(&mut h, &file, "m.requestLocationUpdates(", 3);
    wait(&mut h, "LocationManager.java", |a| a.tabs[a.active].path == lm);
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].contains("LocationListener listener)"));
    // inherited, called without a receiver inside the subclass
    goto_at(&mut h, &file, "requestLocationUpdates(\"gps\", 0, 0f, l)\n    }", 1);
    wait(&mut h, "LocationManager.java again", |a| a.tabs[a.active].path == lm);
    // a project extension on the library supertype, not in the library: found in the project
    goto_at(&mut h, &file, "m.mine()", 3);
    wait(&mut h, "the extension", |a| {
        let t = &a.tabs[a.active];
        t.path == file && t.text[t.cursor..].starts_with("mine() {}")
    });
    // Find usages of listen(act) also lists listen(svc): both are a Context
    open(&mut h, &file);
    place_cursor(&mut h, "listen(act)", 1);
    key(&mut h, Modifiers::ALT, Key::F7);
    wait(&mut h, "usages", |a| a.find_rx.is_none() && a.found.iter().any(|l| l.line == 20));
    let lines: Vec<usize> = h.state().found.iter().map(|l| l.line).collect();
    assert_eq!(lines, [19, 20], "listen(act) and listen(svc): both take a Context");
    drop(h);
    drop(f);
    // an imported library class named like a Kotlin type is that class
    let result = ("demo/geo/Result.java", "package demo.geo;\n\npublic class Result {\n    public int value(int dflt) { return dflt; }\n}\n");
    let kt = "package com.demo.loc\n\nimport demo.geo.Result\n\nfun f(r: Result) {\n    r.value(1)\n}\n";
    let Some((f, file)) = maven_fixture("gotoresult", &[result], Some(&[result]), kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "value(", 1);
    wait(&mut h, "Result.java", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo/Result.java"));
    wait(&mut h, "the lookup", |a| !a.lib_reading());
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("value(int dflt)"));
}

#[test]
fn e2e_find_usages_reruns_when_the_download_ends_before_its_list() {
    let Some((f, sdk, tracker)) = sdk_fixture("gotousagesrace", false) else { return };
    // a fast stand-in sdkmanager: the download may end before the approximate list
    let tool = f.config.join("sdkmanager");
    let dest = sdk.join("sources/android-34");
    let mut script = String::from("#!/bin/sh\n");
    for (rel, text) in [
        ("android/location/LocationManager.java", LM_JAVA),
        ("android/content/Context.java", CONTEXT_JAVA),
        ("android/app/Activity.java", ACTIVITY_JAVA),
    ] {
        let src = f.config.join(rel.replace('/', "_"));
        std::fs::write(&src, text).unwrap();
        let to = dest.join(rel);
        script.push_str(&format!("mkdir -p '{}' && cp '{}' '{}'\n", to.parent().unwrap().display(), src.display(), to.display()));
    }
    std::fs::write(&tool, script).unwrap();
    std::process::Command::new("chmod").arg("+x").arg(&tool).status().unwrap();
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_SDKMANAGER", &tool) };
    let mut h = f.harness();
    open(&mut h, &tracker);
    wait(&mut h, "resolved", |a| {
        let t = &a.tabs[a.active];
        a.xref.for_file(&t.path, t.rev).is_some()
    });
    place_cursor(&mut h, "getSystemService(\"a\")", 1);
    key(&mut h, Modifiers::ALT, Key::F7);
    // whichever ends first, the list ends exact
    wait(&mut h, "exact", |a| a.found.iter().any(|l| l.line == 30) && a.lib_usages_note.is_none());
    let lines: Vec<usize> = h.state().found.iter().map(|l| l.line).collect();
    assert_eq!(lines, [29, 30]);
    assert!(h.state().fetches.usages_again.is_none());
    // the exact order of the race: the download ended after the search began, then the
    // approximate list arrives; it is searched again at once, not left waiting
    let started = std::time::Instant::now();
    h.state_mut()
        .fetches
        .ended
        .insert("race".into(), (Ok(()), started + std::time::Duration::from_millis(1)));
    let call = crate::resolve::LibCall {
        class: "Context".into(),
        qualified: Some("android.content.Context".into()),
        stars: Vec::new(),
        member: "getSystemService".into(),
        args: Some(vec![vec!["String".into()]]),
        builtin: false,
        java: false,
        fallback: false,
        ..Default::default()
    };
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(super::libsrc_ui::UsagesState::Downloading("race".into())).unwrap();
    h.state_mut().lib_usages_note = Some((call, started, rx));
    h.step();
    assert!(h.state().fetches.usages_again.is_none(), "searched again, not waiting");
    // a rerun waits for its own download, not any
    let call = crate::resolve::LibCall {
        class: "Context".into(),
        qualified: Some("android.content.Context".into()),
        stars: Vec::new(),
        member: "getSystemService".into(),
        args: Some(vec![vec!["String".into()]]),
        builtin: false,
        java: false,
        fallback: false,
        ..Default::default()
    };
    let here = h.state().tabs[h.state().active].path.clone();
    h.state_mut().fetches.usages_again = Some((call, "mine".into(), here));
    h.state_mut().usages_after_download("another");
    assert!(h.state().fetches.usages_again.is_some(), "not that download");
    h.state_mut().usages_after_download("mine");
    assert!(h.state().fetches.usages_again.is_none());
    assert!(!h.state().status.contains("approximate"), "{}", h.state().status);
}

/// A stand-in sdkmanager that logs its calls to `log` and installs LocationManager.java.
fn logging_sdkmanager(f: &Fixture, sdk: &Path, log: &Path) {
    let tool = f.config.join("sdkmanager");
    let src = f.config.join("LocationManager.java");
    std::fs::write(&src, LM_JAVA).unwrap();
    let dest = sdk.join("sources/android-34/android/location");
    std::fs::write(
        &tool,
        format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\nmkdir -p '{}' && cp '{}' '{}/'\n",
            log.display(),
            dest.display(),
            src.display(),
            dest.display()
        ),
    )
    .unwrap();
    std::process::Command::new("chmod").arg("+x").arg(&tool).status().unwrap();
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_SDKMANAGER", &tool) };
}

#[test]
fn e2e_a_name_the_library_supertype_does_not_declare_downloads_nothing() {
    let Some((f, sdk, _tracker)) = sdk_fixture("gotonofetch", false) else { return };
    let log = f.config.join("sdkmanager.log");
    logging_sdkmanager(&f, &sdk, &log);
    let file = f.path("app/src/main/java/com/demo/loc/MyAct.kt");
    std::fs::write(
        &file,
        "package com.demo.loc\n\nimport android.app.Activity\n\nclass MyAct : Activity() {\n    fun go() {\n        val x = listOf(1)\n    }\n}\n\nfun h(a: Activity) {\n    a.getSystemService(\"x\")\n}\n",
    )
    .unwrap();
    let mut h = f.harness();
    // Activity's class file has no listOf: no SDK download, the name search as before
    goto_at(&mut h, &file, "listOf(", 1);
    steps(&mut h, 20);
    assert_eq!(h.state().fetches.started, 0, "{}", h.state().status);
    assert!(!log.exists(), "sdkmanager ran");
    // Find usages on it: the project search, not a library one, and still no download
    place_cursor(&mut h, "listOf(", 1);
    key(&mut h, Modifiers::ALT, Key::F7);
    steps(&mut h, 20);
    assert!(!h.state().found_title.contains("(library)"), "{}", h.state().found_title);
    assert_eq!(h.state().fetches.started, 0);
    assert!(!log.exists());
    // a member Activity inherits from Context: Activity's class file names its supertype, whose
    // class file declares it, so the sources are fetched
    goto_at(&mut h, &file, "getSystemService(", 1);
    wait(&mut h, "the download", |a| a.fetches.started == 1);
}

#[test]
fn e2e_goto_a_star_imported_receiver_downloads_its_missing_sources() {
    let Some((f, sdk, _tracker)) = sdk_fixture("gotostar", false) else { return };
    let log = f.config.join("sdkmanager.log");
    logging_sdkmanager(&f, &sdk, &log);
    let file = f.path("app/src/main/java/com/demo/loc/Star.kt");
    std::fs::write(
        &file,
        "package com.demo.loc\n\nimport android.app.Activity\nimport android.location.*\n\nfun g(a: Activity, m: LocationManager, l: LocationListener) {\n    m.requestLocationUpdates(\"gps\", 0, 0f, l)\n}\n",
    )
    .unwrap();
    let mut h = f.harness();
    goto_at(&mut h, &file, "requestLocationUpdates(", 1);
    let lm = sdk.join("sources/android-34/android/location/LocationManager.java");
    wait(&mut h, "downloaded and opened", |a| a.tabs[a.active].path == lm);
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].contains("LocationListener listener)"));
    assert!(log.exists());
}

#[test]
fn e2e_goto_on_a_class_no_library_has_falls_back_to_the_name_search() {
    // a generated (or not yet indexed) class: no library declares it, so the project's `ping`
    let Some((f, _sdk, _tracker)) = sdk_fixture("gotogenerated", true) else { return };
    let file = f.path("app/src/main/java/com/demo/loc/Use.kt");
    std::fs::write(&file, "package com.demo.loc\n\nimport com.demo.gen.Generated\n\nfun f(g: Generated) {\n    g.ping()\n}\n").unwrap();
    let other = f.path("app/src/main/java/com/demo/loc/Ping.kt");
    std::fs::write(&other, "package com.demo.loc\n\nfun ping() {}\n").unwrap();
    let mut h = f.harness();
    goto_at(&mut h, &file, "ping()", 1);
    wait(&mut h, "Ping.kt", |a| a.tabs[a.active].path == other);
    assert_eq!(h.state().fetches.started, 0);
    // Find usages on it: the project's, like the jump
    open(&mut h, &file);
    place_cursor(&mut h, "ping()", 1);
    key(&mut h, Modifiers::ALT, Key::F7);
    wait(&mut h, "by name", |a| a.found_title == "References to `ping`");
}

#[test]
fn e2e_goto_an_extension_downloads_one_library_per_jump_not_a_chain() {
    // spin is declared in two libraries without sources, both for another receiver
    let other = ("demo/geo/Other.java", "package demo.geo;\n\npublic class Other {}\n");
    let base_ext = ("demo/geo/BaseExtKt.java", "package demo.geo;\n\npublic final class BaseExtKt {\n    public static void spin(Other o, int n) {}\n}\n");
    let geo_ext = ("demo/geo2/ExtKt.java", "package demo.geo2;\n\nimport demo.geo.Other;\n\npublic final class ExtKt {\n    public static void spin(Other o, int n) {}\n}\n");
    let java = [("demo/geo/Locator.java", GEO_JAVA), ("demo/geo/Base.java", GEO_BASE), other, base_ext, geo_ext];
    let Some((f, file)) = two_lib_fixture(
        "gotoextchain",
        &java,
        &["demo/geo/Locator", "demo/geo/Base", "demo/geo/Other", "demo/geo/BaseExtKt"],
        "package com.demo.loc\n\nimport demo.geo.Locator\n\nfun find(l: Locator) {\n    l.spin(2)\n}\n",
    ) else {
        return;
    };
    let home = f.config.join("gradle-home/caches/modules-2/files-2.1/demo.lib");
    let repo = f.config.join("repo/demo/lib");
    let jar = |path: &Path, files: &[(&str, &str)]| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (n, t) in files {
            z.start_file(*n, zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut z, t.as_bytes()).unwrap();
        }
        z.finish().unwrap();
    };
    // base: Locator's sources stay in the Gradle cache, its extension file only in the repository
    jar(&home.join("base/1.0/bbb/base-1.0-sources.jar"), &[("demo/geo/Locator.java", GEO_JAVA), ("demo/geo/Base.java", GEO_BASE), other]);
    std::fs::remove_file(home.join("base/1.0/bbb/base-1.0-sources.jar")).unwrap();
    jar(&repo.join("base/1.0/base-1.0-sources.jar"), &[("demo/geo/BaseExt.kt", "package demo.geo\n\nfun Other.spin(n: Int) {}\n")]);
    jar(&repo.join("geo/1.0/geo-1.0-sources.jar"), &[("demo/geo2/Ext.kt", "package demo.geo2\n\nimport demo.geo.Other\n\nfun Other.spin(n: Int) {}\n")]);
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 2);
    goto_at(&mut h, &file, "spin(", 1);
    wait(&mut h, "settled", |a| !a.fetches.ended.is_empty() && !a.lib_reading());
    steps(&mut h, 30);
    assert_eq!(h.state().fetches.started, 1, "one download, then no more: {}", h.state().status);
}

#[test]
fn e2e_a_source_in_a_jar_is_read_with_a_size_limit_and_kept_when_not_utf8() {
    let d = std::env::temp_dir().join(format!("dl-entry-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    let jar = d.join("x-sources.jar");
    let mut z = zip::ZipWriter::new(std::fs::File::create(&jar).unwrap());
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    z.start_file("Big.java", opts).unwrap();
    std::io::Write::write_all(&mut z, &vec![b'a'; (crate::libs::MAX_ENTRY + 10) as usize]).unwrap();
    z.start_file("Latin.java", opts).unwrap();
    std::io::Write::write_all(&mut z, b"class L { /* caf\xe9 */ }").unwrap();
    z.finish().unwrap();
    let at = |e: &str| PathBuf::from(format!("{}!/{e}", jar.display()));
    assert!(crate::libs::read_entry(&at("Big.java")).is_none(), "over the limit");
    assert!(crate::libs::read_entry(&at("Latin.java")).is_some_and(|t| t.starts_with("class L")));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn e2e_goto_a_call_opens_the_method_not_a_field_of_the_same_name() {
    let resp = ("demo/geo/Resp.java", "package demo.geo;\n\npublic class Resp {\n    private final String body = \"\";\n    public String body() { return body; }\n}\n");
    let kt = "package com.demo.loc\n\nimport demo.geo.Resp\n\nfun f(r: Resp) {\n    r.body()\n}\n";
    let Some((f, file)) = maven_fixture("gotofield", &[resp], Some(&[resp]), kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "body()", 1);
    wait(&mut h, "Resp.java", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo/Resp.java"));
    wait(&mut h, "the lookup", |a| !a.lib_reading());
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("body() {"), "the method, no picker");
}

#[test]
fn e2e_goto_on_an_sdk_call_without_an_sdk_says_so_and_never_opens_the_project_function() {
    let Some((f, _sdk, tracker)) = sdk_fixture("gotonosdk", true) else { return };
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_ANDROID_SDK", "/nonexistent/droid-lite-no-sdk") };
    let mut h = f.harness();
    goto_at(&mut h, &tracker, "requestLocationUpdates(provider", 1);
    wait(&mut h, "the message", |a| a.status.contains("No Android SDK found"));
    steps(&mut h, 10);
    let t = tab(&h);
    assert_eq!(t.path, tracker);
    assert!(!t.text[t.cursor..].starts_with("requestLocationUpdates()"), "not the project's override");
}

#[test]
fn e2e_goto_on_a_star_imported_sdk_call_without_an_sdk_says_so() {
    let Some((f, _sdk, tracker)) = sdk_fixture("gotostarnosdk", true) else { return };
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_ANDROID_SDK", "/nonexistent/droid-lite-no-sdk") };
    let file = f.path("app/src/main/java/com/demo/loc/Star.kt");
    std::fs::write(
        &file,
        "package com.demo.loc\n\nimport android.location.*\n\nfun g(m: LocationManager, l: LocationListener) {\n    m.requestLocationUpdates(\"gps\", 0, 0f, l)\n}\n",
    )
    .unwrap();
    let mut h = f.harness();
    goto_at(&mut h, &file, "requestLocationUpdates(", 1);
    wait(&mut h, "the message", |a| a.status.contains("No Android SDK found"));
    steps(&mut h, 10);
    assert_ne!(tab(&h).path, tracker, "not the project's requestLocationUpdates()");
}

#[test]
fn e2e_goto_right_after_an_edit_waits_for_the_resolver_instead_of_guessing_by_name() {
    let Some((f, sdk, tracker)) = sdk_fixture("gotoafteredit", true) else { return };
    let mut h = f.harness();
    open(&mut h, &tracker);
    wait(&mut h, "resolved", |a| {
        let t = &a.tabs[a.active];
        a.xref.for_file(&t.path, t.rev).is_some()
    });
    // an edit: this version of the file is not read yet when the jump is asked
    place_cursor(&mut h, "fun trim() {}", 13);
    type_text(&mut h, " ");
    place_cursor(&mut h, "requestLocationUpdates(provider", 1);
    h.state_mut().goto_definition();
    assert!(h.state().status.starts_with("Reading `"), "{}", h.state().status);
    let lm = sdk.join("sources/android-34/android/location/LocationManager.java");
    wait(&mut h, "LocationManager.java", |a| a.tabs[a.active].path == lm);
}

#[test]
fn e2e_goto_on_a_name_the_resolver_left_unresolved_never_waits() {
    let Some((f, sdk, tracker)) = sdk_fixture("gotonowait", true) else { return };
    let mut h = f.harness();
    open(&mut h, &tracker);
    wait(&mut h, "resolved", |a| {
        let t = &a.tabs[a.active];
        a.xref.for_file(&t.path, t.rev).is_some()
    });
    // a class name in an import line: the file is read, so the jump goes on at once
    place_cursor(&mut h, "LocationManager\nimport android.content", 0);
    h.state_mut().goto_definition();
    assert!(h.state().goto_pending.is_none(), "{}", h.state().status);
    steps(&mut h, 30);
    assert!(!h.state().status.starts_with("Reading `"), "{}", h.state().status);
    // a dotted name in a read-only SDK source: no resolver reads it, no wait either
    goto_at(&mut h, &tracker, "requestLocationUpdates(provider", 1);
    let lm = sdk.join("sources/android-34/android/location/LocationManager.java");
    wait(&mut h, "LocationManager.java", |a| a.tabs[a.active].path == lm);
    place_cursor(&mut h, "util.List", 5);
    h.state_mut().goto_definition();
    assert!(h.state().goto_pending.is_none(), "a read-only tab does not wait");
}

#[test]
fn e2e_without_an_sdk_an_inherited_member_never_opens_a_project_function_of_its_name() {
    let Some((f, _sdk, _tracker)) = sdk_fixture("gotoinheritnosdk", true) else { return };
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_ANDROID_SDK", "/nonexistent/droid-lite-no-sdk") };
    let file = f.path("app/src/main/java/com/demo/loc/MyAct.kt");
    std::fs::write(
        &file,
        "package com.demo.loc\n\nimport android.app.Activity\n\nclass MyAct : Activity()\n\nfun go(a: MyAct) {\n    a.getSystemService(\"x\")\n}\n",
    )
    .unwrap();
    let other = f.path("app/src/main/java/com/demo/loc/Other.kt");
    std::fs::write(&other, "package com.demo.loc\n\nclass Other {\n    fun getSystemService(name: String) {}\n}\n").unwrap();
    let mut h = f.harness();
    goto_at(&mut h, &file, "getSystemService(", 1);
    wait(&mut h, "the message", |a| a.status.contains("No Android SDK found"));
    steps(&mut h, 10);
    assert_eq!(tab(&h).path, file, "not Other.getSystemService");
}

#[test]
fn e2e_find_usages_right_after_an_edit_waits_for_the_resolver_too() {
    let Some((f, _sdk, tracker)) = sdk_fixture("refsafteredit", true) else { return };
    let mut h = f.harness();
    open(&mut h, &tracker);
    wait(&mut h, "resolved", |a| {
        let t = &a.tabs[a.active];
        a.xref.for_file(&t.path, t.rev).is_some()
    });
    place_cursor(&mut h, "fun trim() {}", 13);
    type_text(&mut h, " ");
    place_cursor(&mut h, "getSystemService(\"a\")", 1);
    // asked before any frame runs: this version of the file cannot be read yet
    let ctx = h.state().ctx.clone().expect("a context");
    h.state_mut().find_references(&ctx);
    assert!(h.state().status.starts_with("Reading `"), "{}", h.state().status);
    wait(&mut h, "the library search", |a| a.found_title.contains("(library)"));
}

#[test]
fn e2e_goto_never_opens_a_private_overload_the_caller_cannot_call() {
    let c = ("demo/geo/C.java", "package demo.geo;\n\npublic class C {\n    public void f(Object o) {}\n    private void f(String s) {}\n}\n");
    let kt = "package com.demo.loc\n\nimport demo.geo.C\n\nfun g(c: C) {\n    c.f(\"x\")\n}\n";
    let Some((f, file)) = maven_fixture("gotoprivate", &[c], Some(&[c]), kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "f(\"x\")", 0);
    wait(&mut h, "C.java", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo/C.java"));
    wait(&mut h, "the lookup", |a| !a.lib_reading());
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("f(Object o)"), "the public one");
}

#[test]
fn e2e_a_stub_opens_again_from_back_or_recent_files() {
    let kt = "package com.demo.loc\n\nimport demo.geo.Locator\n\nfun find(l: Locator) {\n    l.locate(\"home\", 5L)\n}\n";
    let java = [("demo/geo/Locator.java", GEO_JAVA), ("demo/geo/Base.java", GEO_BASE)];
    let Some((f, file)) = maven_fixture_with("stubagain", &java, None, kt, true, None) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "locate(", 1);
    wait(&mut h, "the stub", |a| a.tabs[a.active].path.to_string_lossy().ends_with("(no source)"));
    let stub = tab(&h).path.clone();
    // closed, then opened again by its path (Recent files, Back)
    let i = h.state().active;
    h.state_mut().tabs.remove(i);
    h.state_mut().active = 0;
    steps(&mut h, 3);
    h.state_mut().open_file(&stub, None);
    steps(&mut h, 3);
    assert_eq!(tab(&h).path, stub, "{}", h.state().status);
    assert!(tab(&h).text.contains("locate(String p0, long p1)"));
}

#[test]
fn e2e_goto_fetches_a_farther_exact_overload_when_the_near_one_takes_an_object() {
    // Child (source here) has f(String, Object); Parent (source only in the repository) has the
    // exact f(String, int): a high sum must not hide the Object
    let parent = ("demo/geo/Parent.java", "package demo.geo;\n\npublic class Parent {\n    public void f(String s, int n) {}\n}\n");
    let child = ("demo/geo/Child.java", "package demo.geo;\n\npublic class Child extends Parent {\n    public void f(String s, Object o) {}\n}\n");
    let full = [parent, child];
    let kt = "package com.demo.loc\n\nimport demo.geo.Child\n\nfun g(c: Child) {\n    c.f(\"x\", 1)\n}\n";
    // Child in `base` (its sources in the Gradle cache), Parent in `geo` (sources only in the repository)
    let Some((f, file)) = two_lib_fixture("gotoworst", &full, &["demo/geo/Child"], kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 2);
    goto_at(&mut h, &file, "f(\"x\"", 0);
    wait(&mut h, "Parent.java", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo/Parent.java"));
    wait(&mut h, "the lookup", |a| !a.lib_reading());
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("f(String s, int n)"));
}

#[test]
fn e2e_goto_never_opens_a_package_private_overload() {
    let c = ("demo/geo/C.java", "package demo.geo;\n\npublic class C {\n    public void f(Object o) {}\n    void f(String s) {}\n}\n");
    let kt = "package com.demo.loc\n\nimport demo.geo.C\n\nfun g(c: C) {\n    c.f(\"x\")\n}\n";
    let Some((f, file)) = maven_fixture("gotopackage", &[c], Some(&[c]), kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "f(\"x\")", 0);
    wait(&mut h, "C.java", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo/C.java"));
    wait(&mut h, "the lookup", |a| !a.lib_reading());
    steps(&mut h, 3);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("f(Object o)"));
}

#[test]
fn e2e_goto_an_extension_takes_the_imported_library_s_one_even_when_it_must_be_downloaded() {
    // spin on Locator in two libraries: base (sources here) and geo2 (sources only in the
    // repository); the file imports geo2's
    let base_ext = ("demo/geo/BaseExtKt.java", "package demo.geo;\n\npublic final class BaseExtKt {\n    public static void spin(Locator l, int n) {}\n}\n");
    let geo_ext = ("demo/geo2/ExtKt.java", "package demo.geo2;\n\nimport demo.geo.Locator;\n\npublic final class ExtKt {\n    public static void spin(Locator l, int n) {}\n}\n");
    let java = [("demo/geo/Locator.java", GEO_JAVA), ("demo/geo/Base.java", GEO_BASE), base_ext, geo_ext];
    let Some((f, file)) = two_lib_fixture(
        "gotoextscope",
        &java,
        &["demo/geo/Locator", "demo/geo/Base", "demo/geo/BaseExtKt"],
        "package com.demo.loc\n\nimport demo.geo.Locator\nimport demo.geo2.spin\n\nfun find(l: Locator) {\n    l.spin(2)\n}\n",
    ) else {
        return;
    };
    let home = f.config.join("gradle-home/caches/modules-2/files-2.1/demo.lib");
    let repo = f.config.join("repo/demo/lib");
    let jar = |path: &Path, files: &[(&str, &str)]| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (n, t) in files {
            z.start_file(*n, zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut z, t.as_bytes()).unwrap();
        }
        z.finish().unwrap();
    };
    jar(&home.join("base/1.0/bbb/base-1.0-sources.jar"), &[("demo/geo/Locator.java", GEO_JAVA), ("demo/geo/Base.java", GEO_BASE), ("demo/geo/BaseExt.kt", "package demo.geo\n\nfun Locator.spin(n: Int) {}\n")]);
    jar(&repo.join("geo/1.0/geo-1.0-sources.jar"), &[("demo/geo2/Ext.kt", "package demo.geo2\n\nimport demo.geo.Locator\n\nfun Locator.spin(n: Int) {}\n")]);
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 2);
    goto_at(&mut h, &file, "spin(", 1);
    wait(&mut h, "geo2's Ext.kt", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo2/Ext.kt"));
    assert_eq!(h.state().fetches.started, 1);
}

#[test]
fn e2e_goto_on_an_android_class_the_sdk_lacks_never_opens_a_project_function() {
    let Some((f, _sdk, _tracker)) = sdk_fixture("gotonewer", true) else { return };
    let file = f.path("app/src/main/java/com/demo/loc/Newer.kt");
    std::fs::write(
        &file,
        "package com.demo.loc\n\nimport android.location.GnssFuture\n\nfun g(x: GnssFuture) {\n    x.measure()\n}\n\nclass Mine {\n    fun measure() {}\n}\n",
    )
    .unwrap();
    let mut h = f.harness();
    goto_at(&mut h, &file, "measure()\n}", 0);
    steps(&mut h, 20);
    let t = tab(&h);
    assert!(!t.text[t.cursor..].starts_with("measure() {}"), "not Mine.measure: {}", h.state().status);
}

#[test]
fn e2e_goto_downloads_again_when_its_sources_were_deleted_in_the_session() {
    let kt = "package com.demo.loc\n\nimport demo.geo.Locator\n\nfun find(l: Locator) {\n    l.locate(\"home\", 5L)\n}\n";
    let java = [("demo/geo/Locator.java", GEO_JAVA), ("demo/geo/Base.java", GEO_BASE)];
    let Some((f, file)) = maven_fixture("gotodeleted", &java, Some(&java), kt) else { return };
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    goto_at(&mut h, &file, "locate(", 1);
    wait(&mut h, "Locator.java", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo/Locator.java"));
    let jar = crate::libsrc::cached_sources_jar("demo.lib:geo:1.0").unwrap();
    std::fs::remove_file(&jar).unwrap();
    let i = h.state().active;
    h.state_mut().tabs.remove(i);
    h.state_mut().active = 0;
    steps(&mut h, 3);
    goto_at(&mut h, &file, "locate(", 1);
    wait(&mut h, "downloaded again", |a| a.fetches.started == 2);
    wait(&mut h, "Locator.java again", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo/Locator.java"));
}

#[test]
fn e2e_goto_on_an_imported_library_class_not_indexed_yet_never_opens_a_project_function() {
    let Some((f, _sdk, _tracker)) = sdk_fixture("gotonotsynced", true) else { return };
    let file = f.path("app/src/main/java/com/demo/loc/Api.kt");
    std::fs::write(
        &file,
        "package com.demo.loc\n\nimport com.squareup.retrofit2.Retrofit\n\nfun g(r: Retrofit) {\n    r.create(1)\n}\n\nclass Mine {\n    fun create(n: Int) {}\n}\n",
    )
    .unwrap();
    let mut h = f.harness();
    goto_at(&mut h, &file, "create(1)", 0);
    steps(&mut h, 20);
    let t = tab(&h);
    assert!(!t.text[t.cursor..].starts_with("create(n: Int) {}"), "not Mine.create: {}", h.state().status);
}

/// The opening worker reports each step and the project's name, and ends on the last step.
#[test]
fn e2e_opening_reports_its_name_and_ends_on_the_last_step() {
    let f = Fixture::new("openprogress");
    let h = f.harness();
    let p = h.state().open_progress.lock().unwrap();
    assert_eq!(p.step, super::OPEN_STEPS.len(), "every step ran");
    assert_eq!(
        p.name,
        f.root.file_name().unwrap().to_string_lossy().into_owned()
    );
    assert!(p.files > 0, "the file count is known after the listing");
}

/// Screenshot of the window while a project opens (`DROID_LITE_LOADER_SHOT=<png>`): the loader
/// the owner sees between launch and the first tree.
#[test]
fn e2e_loader_snapshot() {
    let Ok(out) = std::env::var("DROID_LITE_LOADER_SHOT") else {
        return;
    };
    let mut h = Harness::builder()
        .with_size([1440.0, 900.0])
        .build_eframe(|cc| App::new(cc, None));
    let (_tx, rx) = std::sync::mpsc::channel::<super::Opened>();
    h.state_mut().indexing = Some(rx);
    *h.state_mut().open_progress.lock().unwrap() = super::OpenProgress {
        name: "BranchFoundationSdks".into(),
        step: 2,
        files: 1905,
        started: Some(std::time::Instant::now() - Duration::from_millis(1400)),
    };
    steps(&mut h, 3);
    let img = h.render().expect("render needs the wgpu feature");
    img.save(&out).unwrap();
}

/// A project that names ktlint 1.4.0 through Spotless, with a stand-in ktlint: it makes runs of spaces
/// one space, logs its arguments, and answers "broken" like ktlint does: no text and exit code 0. "slow" waits
/// for the file `go`.
fn ktlint_fixture(name: &str) -> (Fixture, PathBuf) {
    let f = Fixture::new(name);
    std::fs::write(
        f.path("build.gradle.kts"),
        "plugins { id(\"com.diffplug.spotless\") version \"8.3.0\" }\nspotless {\n  kotlin { ktlint(\"1.4.0\") }\n}\n",
    )
    .unwrap();
    std::fs::create_dir_all(&f.config).unwrap();
    let (tool, log) = (f.config.join("ktlint"), f.config.join("ktlint.log"));
    std::fs::write(
        &tool,
        format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\nin=$(cat)\ncase \"$in\" in\n*broken*) echo '<stdin>:1:7: Not a valid Kotlin file' >&2; exit 0;;\n*slow*) n=0; while [ ! -e '{}' ] && [ $n -lt 400 ]; do n=$((n+1)); sleep 0.05; done;;\nesac\nprintf '%s\\n' \"$in\" | tr -s ' '\n",
            log.display(),
            f.config.join("go").display()
        ),
    )
    .unwrap();
    std::process::Command::new("chmod").arg("+x").arg(&tool).status().unwrap();
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_KTLINT", &tool) };
    (f, log)
}

/// The active tab's text becomes `text`, as if typed.
fn set_text(h: &mut Harness<'static, App>, text: &str) {
    let a = h.state().active;
    h.state_mut().tabs[a].text = text.into();
    h.state_mut().tabs[a].mark_edited();
}

#[test]
fn e2e_save_formats_with_the_projects_ktlint_only_when_asked() {
    let (f, log) = ktlint_fixture("formatsave");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    let (typed, clean) = ("class  A\nval  b = 1\n", "class A\nval b = 1\n");
    let disk = || std::fs::read_to_string(&user).unwrap();

    // off by default
    assert!(!h.state().settings.format_on_save);
    set_text(&mut h, typed);
    h.state_mut().save();
    h.state_mut().wait_saves();
    steps(&mut h, 5);
    assert!(disk() == typed && !log.exists());

    // auto-save does not format either
    h.state_mut().settings.format_on_save = true;
    set_text(&mut h, &format!("{typed}// 2\n"));
    h.state_mut().autosave();
    h.state_mut().wait_saves();
    steps(&mut h, 5);
    assert!(disk().contains("class  A") && !log.exists());

    // the save does: the answer is in the tab and on disk, the cursor still after "b"
    set_text(&mut h, typed);
    let a = h.state().active;
    focus_editor(&mut h);
    h.state_mut().tabs[a].caret = Some(typed.find("b =").unwrap() + 1);
    steps(&mut h, 2);
    assert_eq!(tab(&h).cursor, typed.find("b =").unwrap() + 1);
    h.state_mut().save();
    wait(&mut h, "formatted", |a| a.tabs[a.active].text == clean);
    h.state_mut().wait_saves();
    steps(&mut h, 3);
    assert!(disk() == clean && !tab(&h).dirty());
    assert_eq!(&clean[..tab(&h).cursor], "class A\nval b");
    let args = std::fs::read_to_string(&log).unwrap();
    assert!(args.contains(&format!("--stdin-path={}", user.display())), "{args}");
    assert!(args.contains("--editorconfig="), "Spotless's own style: {args}");
    assert_eq!(args.lines().count(), 1, "the second write does not format again");

    // another field has the keyboard when the answer comes: it keeps it
    let other = egui::Id::unique("another field");
    set_text(&mut h, typed);
    h.state_mut().save();
    h.ctx.memory_mut(|m| m.request_focus(other));
    wait(&mut h, "formatted again", |a| a.tabs[a.active].text == clean);
    steps(&mut h, 1);
    let editor = egui::Id::unique(("editor", &user));
    assert!(!h.ctx.memory(|m| m.has_focus(editor)), "the editor took the keyboard");
}

#[test]
fn e2e_format_on_save_runs_one_at_a_time_and_skips_a_tab_whose_file_changed() {
    let (f, log) = ktlint_fixture("formatqueue");
    let mut h = f.harness();
    let (user, card) = (
        f.path("app/src/main/java/com/demo/data/User.kt"),
        f.path("app/src/main/java/com/demo/ui/UserCard.kt"),
    );
    h.state_mut().settings.format_on_save = true;
    open(&mut h, &user);
    set_text(&mut h, "val  slow = 1\n");
    h.state_mut().save();
    h.state_mut().wait_saves();
    open(&mut h, &card);
    set_text(&mut h, "val  b = 1\n");
    h.state_mut().save();
    h.state_mut().wait_saves();
    // the first waits for `go`; the second has not started
    wait(&mut h, "the first run", |_| log.exists());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
    // the first file's changed-on-disk bar is up: its answer is dropped, the second file's is used
    let i = h.state().tabs.iter().position(|t| t.path == user).unwrap();
    h.state_mut().tabs[i].disk_changed = true;
    std::fs::write(f.config.join("go"), "").unwrap();
    wait(&mut h, "the second", |a| a.tabs[a.active].text == "val b = 1\n");
    assert_eq!(h.state().tabs[i].text, "val  slow = 1\n");
}

#[test]
fn e2e_format_on_save_never_loses_text() {
    let (f, log) = ktlint_fixture("formatsafe");
    let mut h = f.harness();
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    open(&mut h, &user);
    h.state_mut().settings.format_on_save = true;
    let disk = || std::fs::read_to_string(&user).unwrap();

    // a file ktlint cannot read: no text and exit code 0. The save stays as typed
    let broken = "fun  broken( {\n";
    set_text(&mut h, broken);
    h.state_mut().save();
    wait(&mut h, "reason", |a| a.status.contains("not formatted"));
    assert!(h.state().status.contains("Not a valid Kotlin file"), "{}", h.state().status);
    assert!(disk() == broken && tab(&h).text == broken);

    // typed on and auto-saved while it runs: the answer, for the older text, is dropped
    set_text(&mut h, "val  slow = 1\n");
    h.state_mut().save();
    h.state_mut().wait_saves();
    let typed = "val  slow = 1\nval  more = 2\n";
    set_text(&mut h, typed);
    h.state_mut().autosave();
    h.state_mut().wait_saves();
    std::fs::write(f.config.join("go"), "").unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    let note = loop {
        if let Ok(n) = h.state_mut().format_rx.try_recv() {
            break n;
        }
        assert!(Instant::now() < until, "no answer");
        std::thread::sleep(Duration::from_millis(20));
    };
    h.state_mut().format_tx.send(note).unwrap_or_else(|_| panic!("closed"));
    steps(&mut h, 3);
    assert!(tab(&h).text == typed && disk() == typed);

    // a build script is not formatted
    let runs = std::fs::read_to_string(&log).unwrap().lines().count();
    open(&mut h, &f.path("app/build.gradle.kts"));
    set_text(&mut h, "val  x = 1\n");
    h.state_mut().save();
    h.state_mut().wait_saves();
    steps(&mut h, 5);
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), runs);
}

/// An answer place: the path (below `root` when in it), the 1-based line and the column of byte `o`.
/// A file inside a jar (`x-sources.jar!/a/B.kt`) is read from the jar; what reads as neither (a binary
/// archive) gives line 1, column 0.
fn answer_place(root: &Path, p: &Path, o: usize) -> serde_json::Value {
    let text = std::fs::read_to_string(p).ok().or_else(|| crate::libs::read_entry(p));
    let (l, c) = text.map_or((0, 0), |t| lsp::position(&t, o));
    serde_json::json!([p.strip_prefix(root).unwrap_or(p), l + 1, c])
}

#[test]
fn an_answer_place_reads_its_line_from_a_file_or_a_jar_entry() {
    struct Gone(PathBuf);
    impl Drop for Gone {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("droid-lite-answer-place-{}-{nanos}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let _gone = Gone(root.clone());
    // the emoji is 4 bytes and 2 UTF-16 units: the column after it is 3, not 5
    std::fs::write(root.join("A.kt"), "x\n\u{1F600}yz\n").unwrap();
    let jar = root.join("lib-sources.jar");
    let mut z = zip::ZipWriter::new(std::fs::File::create(&jar).unwrap());
    z.start_file("k/B.kt", zip::write::SimpleFileOptions::default()).unwrap();
    std::io::Write::write_all(&mut z, b"one\ntwo\nthree\n").unwrap();
    z.finish().unwrap();
    let entry = root.join("lib-sources.jar!/k/B.kt");
    assert_eq!(answer_place(&root, &root.join("A.kt"), 7), serde_json::json!(["A.kt", 2, 3]), "a project file, UTF-16 column");
    assert_eq!(answer_place(&root, &entry, 8), serde_json::json!(["lib-sources.jar!/k/B.kt", 3, 0]), "a file inside a jar");
    assert_eq!(answer_place(&root, &jar, 8), serde_json::json!(["lib-sources.jar", 1, 0]), "a binary archive");
}

/// Asks the real window the questions of `DROID_LITE_ASK` (JSON, made from a real project outside
/// this repository) about the project `DROID_LITE_ACCURACY_PROJECT`, and writes its answers to
/// `DROID_LITE_ANSWERS`. No kotlin-lsp runs: these are Droid Lite's own answers.
///
/// `{"requests": [{"id", "kind": "refs" | "def", "file", "line", "col"}, {"id", "kind": "sym" |
/// "text", "query"}]}`, with lines from 1 and UTF-16 columns from 0. Each answer has its places as
/// `[file, line, column]` in the same form, to compare with another tool's.
#[test]
#[ignore = "needs a real project: DROID_LITE_ACCURACY_PROJECT"]
fn answers_on_a_real_project() {
    use serde_json::{Value, json};
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} is not set"));
    let root = std::fs::canonicalize(env("DROID_LITE_ACCURACY_PROJECT")).unwrap();
    let ask: Value = serde_json::from_str(&std::fs::read_to_string(env("DROID_LITE_ASK")).unwrap()).unwrap();
    let _f = Fixture::new("answers"); // its settings folder; it deletes its root, so never the project's path
    // the libraries and the SDK of this machine, as in the app; nothing is downloaded
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::remove_var("DROID_LITE_GRADLE_HOME") };
    unsafe { std::env::remove_var("DROID_LITE_ANDROID_SDK") };
    let project = root.clone();
    let mut h = Harness::builder()
        .with_size([1440.0, 900.0])
        .build_eframe(move |cc| App::new(cc, Some(project)));
    // a real project has text this machine has no font for: a box, as in the app
    h.ctx.set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
    let end = std::time::Instant::now() + Duration::from_secs(600);
    let ready = |a: &App| {
        a.indexing.is_none() && a.index.read().symbol_count() > 0 && a.libs_rx.is_none()
    };
    while !ready(h.state()) && std::time::Instant::now() < end {
        h.step();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(ready(h.state()), "the project or library index is not ready");
    eprintln!("{} library names", h.state().libs.syms.len());
    let place = |p: &Path, o: usize| answer_place(&root, p, o);
    // steps until `done`; false after 30 s
    let until = |h: &mut Harness<'static, App>, done: &dyn Fn(&App) -> bool| {
        let end = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            h.step();
            if done(h.state()) {
                return true;
            }
            if std::time::Instant::now() > end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let mut out = serde_json::Map::new();
    let requests = ask["requests"].as_array().unwrap();
    for (n, q) in requests.iter().enumerate() {
        let text = |k: &str| q[k].as_str().unwrap().to_string();
        let ctx = h.ctx.clone();
        let started;
        let mut answer = match q["kind"].as_str().unwrap() {
            "sym" => {
                let a = h.state();
                // the search alone: reading each hit's file (a whole jar for a library hit) and
                // freeing the hits and the query are not part of it
                let (v, took) = {
                    let query = text("query");
                    let t0 = std::time::Instant::now();
                    let [class, symbol, file, everywhere] = [
                        SearchKind::Class,
                        SearchKind::Symbol,
                        SearchKind::File,
                        SearchKind::Everywhere,
                    ]
                    .map(|k| a.goto_hits(k, &query, &mut super::Wide::default()));
                    let took = t0.elapsed();
                    let hits = |h: &[Hit]| -> Vec<Value> {
                        h.iter().map(|x| json!([place(&x.path, x.offset), x.name])).collect()
                    };
                    let v = json!({"class": hits(&class), "symbol": hits(&symbol),
                        "file": hits(&file), "everywhere": hits(&everywhere)});
                    (v, took)
                };
                started = std::time::Instant::now() - took;
                v
            }
            "text" => {
                started = std::time::Instant::now();
                h.state_mut().search_project(text("query"), false, None, None, &ctx);
                let ok = until(&mut h, &|a| a.find_rx.is_none());
                let found = &h.state().found;
                json!({"ok": ok, "places": found.iter().map(|x| place(&x.path, x.offset)).collect::<Vec<_>>()})
            }
            kind @ ("refs" | "def") => {
                let path = root.join(text("file"));
                h.state_mut().tabs.truncate(8);
                h.state_mut().open_file(&path, None);
                let read = until(&mut h, &|a| {
                    let t = a.tabs.get(a.active);
                    t.is_some_and(|t| t.path == path && a.xref.for_file(&t.path, t.rev).is_some())
                });
                let a = h.state_mut();
                let i = a.active;
                let n = |k: &str| q[k].as_u64().unwrap() as u32;
                let at = lsp::offset(&a.tabs[i].text, n("line") - 1, n("col"));
                a.tabs[i].goto = Some(at);
                steps(&mut h, 3);
                let a = h.state_mut();
                let read = read && a.tabs[a.active].cursor == at;
                let means = match a.resolved_at(at) {
                    Some(crate::resolve::Res::Decls(v)) => json!({"decls": v.iter().map(|d| place(&d.0, d.1)).collect::<Vec<_>>()}),
                    Some(crate::resolve::Res::Local(o)) => json!({"local": place(&path, o)}),
                    Some(crate::resolve::Res::Lib(c)) => json!({"lib": format!("{}.{}", c.class, c.member)}),
                    Some(crate::resolve::Res::None) => json!("none"),
                    None => json!("not read"),
                };
                (a.search, a.usages_popup) = (None, None);
                a.found.clear();
                a.status.clear();
                started = std::time::Instant::now();
                if kind == "refs" {
                    a.find_references(&ctx);
                    let ok = until(&mut h, &|a| a.goto_pending.is_none() && a.find_rx.is_none());
                    let a = h.state();
                    json!({"ok": read && ok, "means": means, "status": a.status,
                        "places": a.found.iter().map(|x| place(&x.path, x.offset)).collect::<Vec<_>>()})
                } else {
                    a.goto_definition();
                    let ok = until(&mut h, &|a| a.goto_pending.is_none() && !a.lib_reading());
                    let a = h.state();
                    let t = &a.tabs[a.active];
                    let places = match &a.search {
                        Some(s) => s.pinned.iter().map(|x| place(&x.path, x.offset)).collect(),
                        None if a.usages_popup.is_some() => vec![place(&path, at)],
                        None if t.path == path && t.goto.unwrap_or(t.cursor) == at => Vec::new(),
                        None => vec![place(&t.path, t.goto.unwrap_or(t.cursor))],
                    };
                    json!({"ok": read && ok, "means": means, "status": a.status, "places": places})
                }
            }
            kind => panic!("unknown kind {kind}"),
        };
        answer["ms"] = json!(started.elapsed().as_millis() as u64);
        assert!(out.insert(text("id"), answer).is_none(), "two requests have one id");
        if (n + 1).is_multiple_of(10) || n + 1 == requests.len() {
            let failed = out.values().filter(|a| a["ok"] == false).count();
            eprintln!("{} answers, {failed} not ok", out.len());
            let files = &h.state().project.as_ref().unwrap().files;
            let files: Vec<&Path> =
                files.iter().map(|p| p.strip_prefix(&root).unwrap_or(p)).collect();
            let all = json!({"answers": &out, "files": files}).to_string();
            // (a run stopped while it writes keeps the last whole file)
            let (to, part) = (env("DROID_LITE_ANSWERS"), env("DROID_LITE_ANSWERS") + ".part");
            std::fs::write(&part, all).unwrap();
            std::fs::rename(part, to).unwrap();
        }
    }
}

const DEMO_FACTORY: (&str, &str) = ("demo/lib/Factory.java", "package demo.lib; public class Factory { public demo.lib.Address make() { return null; } }");
const DEMO_FACTORY_SIMPLE: (&str, &str) = ("demo/lib/Factory.java", "package demo.lib; public class Factory { public Address make() { return null; } }");
const DEMO_ADDRESS: (&str, &str) = ("demo/lib/Address.java", "package demo.lib; public class Address {}");
const DEMO_OPEN: (&str, &str) = ("demo/lib/Address.java", "package demo.lib; public class Address { public void open() {} }");
const DEMO_WRONG: (&str, &str) = ("demo/lib/Wrong.java", "package demo.lib; public class Wrong { public void open() {} }");
const DEMO_RIGHT: (&str, &str) = ("demo/lib/Right.java", "package demo.lib; public class Right { public void open() {} }");
const ADDRESS_JAVA: &str = "package demo.web;\n\npublic final class Address {\n    public static final Companion Companion = new Companion();\n    public Address resolve(String link) { return null; }\n    public Address copyAddress() { return this; }\n    public String getScheme() { return \"\"; }\n    public static final class Companion {\n        public Address toAddressOrNull(String s) { return null; }\n        public Address toPlain(String s) { return null; }\n    }\n}\n";
const FACTORIES_JAVA: &str = "package demo.web; public class FactoriesKt { public static Address toAddress() { return null; } public static Address toPlain(String s) { return null; } }";
const FACTORIES_KT: &str = "package demo.web\nimport demo.web.Address\nfun toAddress(): Address = Address()\nfun String.toPlain() = Address()\n";
const ADDRESS_KT: &str = "package demo.web\n\nclass Address {\n    fun resolve(link: String): Address = this\n    fun copyAddress(): Address = this\n\n    val scheme: String = \"\"\n\n    companion object {\n        fun String.toAddressOrNull(): Address? = null\n        fun String.toPlain() = Address()\n    }\n}\n";
const ADDRESS_USE: &str = "package com.demo.loc\n\nimport demo.web.Address.Companion.toAddressOrNull\nimport demo.web.toPlain\nimport demo.web.Address\n\nclass Paths {\n    fun resolve(name: String): String = name\n}\n\nfun isOurs(url: String): Boolean {\n    val home = demo.web.toAddress()\n    home.resolve(url)\n    val target = home.copyAddress()\n    val maybe = \"x\".toAddressOrNull() ?: return false\n    maybe.resolve(url) // nullable\n    \"x\".toPlain().resolve(\"plain\")\n    return target.scheme == home.scheme\n}\n";

#[test]
fn e2e_goto_a_member_of_a_value_a_library_call_returned_opens_the_library_member() {
    let java = [("demo/web/Address.java", ADDRESS_JAVA), ("demo/web/FactoriesKt.java", FACTORIES_JAVA)];
    let sources = [("demo/web/Address.kt", ADDRESS_KT), ("demo/web/Factories.kt", FACTORIES_KT)];
    let (_f, file, mut h) = returned_harness(maven_fixture("gotoreturned", &java, Some(&sources), ADDRESS_USE));
    let lib = |a: &App| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/web/Address.kt");
    goto_at(&mut h, &file, "resolve(url)\n", 1);
    wait(&mut h, "Address.kt", lib);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("resolve(link: String)"), "{}", h.state().status);
    // Two links on, through the library member whose return type ordinary inference lacks.
    goto_at(&mut h, &file, "scheme ==", 1);
    steps(&mut h, 3);
    assert!(lib(h.state()) && tab(&h).text[tab(&h).cursor..].starts_with("scheme: String"), "{}", h.state().status);
    for needle in ["resolve(url) // nullable", "resolve(\"plain"] {
        goto_at(&mut h, &file, needle, 1);
        wait(&mut h, "project resolve", |a| {
            let t = &a.tabs[a.active];
            t.path == file && t.text[t.cursor..].starts_with("resolve(name: String)")
        });
    }
}

#[test]
fn e2e_returned_builtin_falls_back_to_a_project_extension() {
    let java = [("demo/lib/Factory.java", "package demo.lib; public class Factory { public java.lang.String label() { return null; } }")];
    let kt = "package demo.app\nimport demo.lib.Factory\nfun String.slug() = this\nfun use(api: Factory) = api.label().slug()\n";
    let (_f, file, mut h) = returned_harness(maven_fixture("returnedbuiltin", &java, Some(&java), kt));
    goto_at(&mut h, &file, "slug()\n", 1);
    assert!(tab(&h).path == file && tab(&h).text[tab(&h).cursor..].starts_with("slug() ="), "{}", h.state().status);
}

#[test]
fn e2e_returned_star_import_and_same_package_alias_fall_back() {
    let java = [
        ("demo/lib/Factory.java", "package demo.lib; public class Factory { public right.Address make() { return null; } }"),
        ("right/Address.java", "package right; public class Address { public void open() {} }"),
        ("wrong/Address.java", "package wrong; public class Address { public void open() {} }"),
    ];
    let kt = "package demo.app\nimport demo.lib.Factory\nimport right.Address\nfun Address.open() = Unit\nfun use(factory: Factory) = factory.make().open()\n";
    let mut sources = vec![
        java[1], java[2],
        ("demo/lib/Factory.kt", "package demo.lib\nimport right.*\nclass Factory { fun make(): Address = TODO() }"),
    ];
    for alias in [false, true] {
        if alias {
            sources[2].1 = "package demo.lib\nimport wrong.*\nclass Factory { fun make(): Address = TODO() }";
            sources.push(("demo/lib/Alias.kt", "package demo.lib\ntypealias Address = right.Address"));
        }
        returned_project_open(maven_fixture("returnedstar", &java, Some(&sources), kt));
    }
}

#[test]
fn e2e_returned_nullable_receiver_uses_the_project_fallback() {
    let java = [
        ("demo/lib/Address.java", "package demo.lib; public class Address { public void ping() {} }"),
        ("demo/lib/Factory.java", "package demo.lib; public class Factory { public Address maybeAddress() { return null; } }"),
    ];
    let sources = [
        java[0],
        ("demo/lib/Factory.kt", "package demo.lib\nimport demo.lib.Address\nclass Factory { fun maybeAddress(): Address? = null }\n"),
    ];
    let kt = "package demo.app\nimport demo.lib.Address\nimport demo.lib.Factory\nfun Address?.ping() = Unit\nfun use(api: Factory) {\n    api.maybeAddress().ping() // nullable\n    api.maybeAddress()?.ping() // safe\n    api.maybeAddress()!!.ping() // asserted\n    val address = api.maybeAddress() ?: return\n    address.ping() // narrowed\n}\n";
    let (_f, file, mut h) = returned_harness(maven_fixture("returnednullable", &java, Some(&sources), kt));
    for needle in ["ping() // nullable", "ping() // safe", "ping() // asserted", "ping() // narrowed"] {
        goto_at(&mut h, &file, needle, 1);
        wait(&mut h, "project ping", |a| {
            let t = &a.tabs[a.active];
            t.path == file && t.text[t.cursor..].starts_with("ping() = Unit")
        });
    }
}

#[test]
fn e2e_returned_explicit_star_and_same_package_extensions_fall_back() {
    let java = [DEMO_FACTORY,
        ("demo/lib/Address.java", "package demo.lib; public class Address { public void open(int n) {} public void to(int value) {} }"),
        ("demo/ext/ToolsKt.java", "package demo.ext; public class ToolsKt { public static void open(demo.lib.Address address, String s) {} }")];
    let sources = [java[0], java[1],
        ("demo/ext/Tools.kt", "package demo.ext\nimport demo.lib.Address\nfun Address.open(s: String) {}\n")];
    for (package, import, call) in [
        ("demo.app", "import demo.ext.open", "open(\"x\")"),
        ("demo.app", "import demo.ext.*", "open(\"x\")"),
        ("demo.ext", "", "open(\"x\")"),
        ("demo.ext // client", "", "open(\"x\")"),
        ("demo.app", "", "to(\"x\")"),
    ] {
        let kt = format!("package {package}\nimport demo.lib.Factory\n{import}\nfun use(factory: Factory) = factory.make().{call}\n");
        let (_f, file, mut h) = returned_harness(maven_fixture("returnedextscope", &java, Some(&sources), &kt));
        r5_stays_at_use(&mut h, &file, call);
    }
}

fn returned_harness(fixture: Option<(Fixture, PathBuf)>) -> (Fixture, PathBuf, Harness<'static, App>) {
    let (f, file) = fixture.unwrap();
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    (f, file, h)
}

fn returned_project_open(fixture: Option<(Fixture, PathBuf)>) {
    let (_f, file, mut h) = returned_harness(fixture);
    goto_at(&mut h, &file, "open()\n", 1);
    wait(&mut h, "project declaration", |a| {
        let t = &a.tabs[a.active];
        t.path == file && t.text[t.cursor..].starts_with("open() = Unit")
    });
}

fn returned_choices<'a>(h: &'a mut Harness<'static, App>, file: &Path, call: &str) -> &'a [Hit] {
    goto_at(h, file, call, 1);
    wait(h, "both overloads", |a| a.search.as_ref().is_some_and(|s| s.hits.len() == 2));
    assert_eq!(tab(h).path, file);
    &h.state().search.as_ref().unwrap().hits
}

#[test]
fn e2e_r3_returned_star_receiver_does_not_choose_an_unrelated_factory() {
    let java = [
        ("right/Factory.java", "package right; public class Factory { public Right make(CharSequence s) { return null; } }"),
        ("right/Right.java", "package right; public class Right { public void open() {} }"),
        ("wrong/Factory.java", "package wrong; public class Factory { public Wrong make(String s) { return null; } }"),
        ("wrong/Wrong.java", "package wrong; public class Wrong { public void open() {} }"),
    ];
    let kt = "package demo.app\nimport right.*\nfun Right.open() = Unit\nfun use(api: Factory) = api.make(\"x\").open()\n";
    returned_project_open(maven_fixture("r3starreceiver", &java, Some(&java), kt));
}

#[test]
fn e2e_returned_ambiguous_factory_overloads_fall_back() {
    let generic = "public <T extends Number> Wrong make(java.util.List<T> xs) { return null; } public Right make(java.util.Collection<String> xs) { return null; }";
    let generic_kt = "fun <T : Number> make(xs: List<T>): Wrong = TODO()\n    fun make(xs: Collection<String>): Right = TODO()";
    for (java, kotlin, param, arg) in [
        (generic, Some(generic_kt), "xs: List<String>", "listOf(\"x\")"),
        (generic, None, "xs: List<String>", "xs"),
        ("public Wrong make(String s) { return null; } public Right make(Object s) { return null; }",
            Some("fun make(s: String): Wrong = TODO()\n    fun make(s: Any?): Right = TODO()"), "s: String?", "s"),
    ] {
        let factory = format!("package demo.lib; public class Factory {{ {java} }}");
        let java = [("demo/lib/Factory.java", factory.as_str()), DEMO_WRONG, DEMO_RIGHT];
        let factory = format!("package demo.lib\nclass Factory {{\n    {}\n}}", kotlin.unwrap_or_default());
        let sources = [("demo/lib/Factory.kt", factory.as_str()), java[1], java[2]];
        let kt = format!("package demo.app\nimport demo.lib.Factory\nimport demo.lib.Right\nfun Right.open() = Unit\nfun use(factory: Factory, {param}) = factory.make({arg}).open()\n");
        returned_project_open(maven_fixture("ambiguousfactory", &java, kotlin.map(|_| sources.as_slice()), &kt));
    }
}

#[test]
fn e2e_r3_returned_generic_final_member_offers_both_overloads() {
    let java = [
        DEMO_FACTORY,
        ("demo/lib/Address.java", "package demo.lib; public class Address { public void open(java.util.List<Number> xs) {} public void open(java.util.Collection<String> xs) {} }"),
    ];
    let kt = "package demo.app\nimport demo.lib.Factory\nfun use(factory: Factory, xs: List<String>) = factory.make().open(xs)\n";
    let (_f, file, mut h) = returned_harness(maven_fixture("r3genericfinal", &java, Some(&java), kt));
    let hits = returned_choices(&mut h, &file, "open(xs)");
    assert!(hits.iter().all(|hit| hit.path.to_string_lossy().ends_with("!/demo/lib/Address.java")));
    assert_ne!(hits[0].offset, hits[1].offset);
}

#[test]
fn e2e_r3_ordinary_extensions_keep_both_source_files() {
    let java = [
        ("preferred/ToolsKt.java", "package preferred; public class ToolsKt { public static void open(String a, CharSequence b) {} }"),
        ("fallback/ToolsKt.java", "package fallback; public class ToolsKt { public static void open(String a, String b) {} }"),
    ];
    let sources = [
        ("preferred/Tools.kt", "package preferred\nfun String.open(s: CharSequence) {}"),
        ("fallback/Tools.kt", "package fallback\nfun String.open(s: String) {}"),
    ];
    let kt = "package demo.app\nimport preferred.open\nimport fallback.*\nfun use() = \"x\".open(\"y\")\n";
    let (_f, file, mut h) = returned_harness(maven_fixture_with("r3ordinaryext", &java, None, kt, false, Some(&sources)));
    goto_at(&mut h, &file, "open(\"y\")", 1);
    wait(&mut h, "both extensions", |a| a.search.as_ref().is_some_and(|s| s.hits.len() == 2));
    let hits = &h.state().search.as_ref().unwrap().hits;
    for package in ["preferred", "fallback"] {
        assert!(hits.iter().any(|hit| hit.path.to_string_lossy().ends_with(&format!("!/{package}/Tools.kt"))));
    }
}

#[test]
fn e2e_r3_ordinary_java_call_opens_a_kotlin_member_extension() {
    let java = [
        ("demo/lib/Tools.java", "package demo.lib; public class Tools { public Address build(String s) { return null; } }"),
        DEMO_ADDRESS,
    ];
    let sources = [
        ("demo/lib/Tools.kt", "package demo.lib\nclass Tools { fun String.build(): Address = TODO() }"),
        java[1],
    ];
    let (_f, file, mut h) = returned_java_harness("r3javamemberext", &java, Some(&sources),
        "package demo.app;\nimport demo.lib.Tools;\nclass Use { void use(Tools tools) { tools.build(\"x\"); } }");
    goto_at(&mut h, &file, "build(\"x\")", 1);
    wait(&mut h, "Tools.kt", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/lib/Tools.kt"));
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("build(): Address"));
}

#[test]
fn e2e_r3_ordinary_unfinished_lambda_keeps_the_arguments() {
    let java = [("demo/lib/Factory.java", "package demo.lib; public class Factory { public void open(String s, Runnable r) {} public void open(int n, Runnable r) {} }")];
    let sources = [("demo/lib/Factory.kt", "package demo.lib\nclass Factory {\n    fun open(s: String, block: () -> Unit) {}\n    fun open(n: Int, block: () -> Unit) {}\n}")];
    let kt = "package demo.app\nimport demo.lib.Factory\nfun use(api: Factory) = api.open(\"x\") {";
    let (_f, file, mut h) = returned_harness(maven_fixture("r3unfinishedlambda", &java, Some(&sources), kt));
    goto_at(&mut h, &file, "open(\"x\")", 1);
    wait(&mut h, "Factory.kt", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/lib/Factory.kt"));
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("open(s: String"));
}

#[test]
fn e2e_r3_returned_find_references_uses_the_indexed_project_answer() {
    let f = Fixture::create("r3returnedreferences", false);
    let file = f.path("app/src/main/java/com/demo/ui/Use.kt");
    let kt = "package demo.app\nimport demo.lib.Address\nimport demo.lib.Factory\nfun Address.describe() {}\nfun use(factory: Factory) = factory.make().describe()\n";
    std::fs::write(&file, kt).unwrap();
    std::fs::write(file.with_file_name("Other.kt"), "package demo.other\nfun describe() {}\nfun unrelated() = describe()\n").unwrap();
    let mut h = f.harness();
    open(&mut h, &file);
    wait(&mut h, "indexed extension", |a| {
        let t = &a.tabs[a.active];
        a.xref.for_file(&file, t.rev).and_then(|refs| refs.at(kt.rfind("describe").unwrap()))
            .is_some_and(|r| matches!(r, crate::resolve::Res::Decls(ds)
                if ds.as_slice() == [(file.clone(), kt.find("describe").unwrap())]))
    });
    place_cursor(&mut h, "describe()\n", 1);
    key(&mut h, Modifiers::ALT, Key::F7);
    wait(&mut h, "references", |a| a.find_rx.is_none() && !a.found.is_empty());
    let found = &h.state().found;
    assert_eq!(found.len(), 2, "{}", h.state().found_title);
    assert!(found.iter().all(|hit| hit.path == file));
    assert!(found.iter().any(|hit| hit.text.contains("fun Address.describe()")));
    assert!(found.iter().any(|hit| hit.text.contains("factory.make().describe()")));
}

#[test]
fn e2e_r4_ordinary_recursive_inference_keeps_the_project_extension() {
    let java = [DEMO_FACTORY_SIMPLE, DEMO_ADDRESS];
    let kt = "package demo.app\nimport demo.lib.Factory\nfun use(factory: Factory) = factory.make().asLocal()?.open()\n";
    let fixture = maven_fixture("r4inference", &java, Some(&java), kt).unwrap();
    let defs = fixture.1.with_file_name("Local.kt");
    std::fs::write(&defs, "package demo.app\nimport demo.lib.Address\nfun Address.asLocal(): Local = Local()\nclass Local { fun open() {} }\nclass Other { fun open() {} }\n").unwrap();
    let (_f, file, mut h) = returned_harness(Some(fixture));
    goto_at(&mut h, &file, "open()", 1);
    assert_eq!(tab(&h).path, defs);
    assert_eq!(tab(&h).cursor, tab(&h).text.find("open").unwrap());
}

#[test]
fn e2e_r4_ordinary_cached_extension_preserves_the_source_scan() {
    let java = [("demo/lib/ToolsKt.java", "package demo.lib; public class ToolsKt { public static void open(String receiver, String s) {} }")];
    let cached = [("demo/lib/Tools.kt", "package demo.lib\nfun String.open (s: String) {}\n")];
    let kt = "package demo.app\nimport demo.lib.open\nfun use() = \"x\".open(\"y\")\n";
    let (_f, file, mut h) = returned_harness(maven_fixture_with("r4scanned", &java, None, kt, false, Some(&cached)));
    goto_at(&mut h, &file, "open(\"y\")", 1);
    assert_eq!(tab(&h).path, file);
    assert!(h.state().search.is_none());
    assert_eq!(h.state().fetches.started, 0);
}

#[test]
fn e2e_r4_returned_member_lists_inherited_overloads() {
    let java = [
        DEMO_FACTORY,
        ("demo/lib/Address.java", "package demo.lib; public class Address extends Base { public void open(Object x) {} }"),
        ("demo/lib/Base.java", "package demo.lib; public class Base { public void open(String x) {} }"),
    ];
    let kt = "package demo.app\nimport demo.lib.Factory\nfun use(factory: Factory) = factory.make().open(\"x\")\n";
    let (_f, file, mut h) = returned_harness(maven_fixture("r4inherited", &java, Some(&java), kt));
    let hits = returned_choices(&mut h, &file, "open(\"x\")");
    for (path, source) in &java[1..] {
        assert!(hits.iter().any(|hit| hit.path.to_string_lossy().ends_with(path)
            && hit.offset == source.find("open").unwrap()));
    }
    drop(h);
    drop(_f);
    let (_f, file, mut h) = returned_harness(maven_fixture("r7stubcache", &java, None, kt));
    for i in 0..49 {
        h.state_mut().fetches.chain_stubs.insert(PathBuf::from(format!("old-{i}")), String::new());
    }
    for hit in returned_choices(&mut h, &file, "open(\"x\")").to_vec() {
        h.state_mut().open_file(&hit.path, Some(hit.offset));
        steps(&mut h, 2);
        assert_eq!(tab(&h).path, hit.path);
        assert!(tab(&h).text[tab(&h).cursor..].starts_with("open("));
    }
}

#[test]
fn e2e_r4_returned_java_simple_name_can_be_inherited() {
    let java = [
        ("demo/lib/Factory.java", "package demo.lib; import other.Address; public class Factory extends Base { public Address make() { return new Address(); } }"),
        ("demo/lib/Base.java", "package demo.lib; public class Base { public static class Address { public void open() {} } }"),
        ("other/Address.java", "package other; public class Address { public void open() {} }"),
    ];
    let kt = "package demo.app\nimport demo.lib.Factory\nimport demo.lib.Base.Address\nfun Address.open() = Unit\nfun use(factory: Factory) = factory.make().open()\n";
    returned_project_open(maven_fixture("r4inheritedtype", &java, Some(&java), kt));
}

#[test]
fn e2e_r4_returned_member_lists_kotlin_overloads() {
    for (name, binary, members, call, needle) in [
        ("r4typeargs", "public void open() {} public <T> void open(int marker) {}", "fun open() {}\n    fun <T> open(marker: Int = 0) {}",
            "fun use(factory: Factory) = factory.make().open<String>()", "open<String>"),
        ("r4shadowtype", "public void open(String s) {} public void open(Object s) {}", "fun open(s: String) {}\n    fun open(s: Any?) {}",
            "fun <String> use(factory: Factory, value: String) = factory.make().open(value)", "open(value)"),
    ] {
        let binary = format!("package demo.lib; public class Address {{ {binary} }}");
        let java = [DEMO_FACTORY, ("demo/lib/Address.java", binary.as_str())];
        let address = format!("package demo.lib\nclass Address {{\n    {members}\n}}");
        let sources = [java[0], ("demo/lib/Address.kt", &address)];
        let kt = format!("package demo.app\nimport demo.lib.Factory\n{call}\n");
        let (_f, file, mut h) = returned_harness(maven_fixture(name, &java, Some(&sources), &kt));
        let hits = returned_choices(&mut h, &file, needle);
        for (offset, _) in address.match_indices("open(") {
            assert!(hits.iter().any(|hit| hit.path.to_string_lossy().ends_with("!/demo/lib/Address.kt")
                && hit.offset == offset));
        }
    }
}

#[test]
fn e2e_r4_builtin_member_blocks_the_extension_origin() {
    let java = [
        DEMO_OPEN,
        ("demo/lib/ToolsKt.java", "package demo.lib; public class ToolsKt { public static Address compareTo(String a, String b) { return null; } }"),
    ];
    let sources = [java[0], ("demo/lib/Tools.kt", "package demo.lib\nfun String.compareTo(other: String): demo.lib.Address = TODO()\n")];
    let kt = "package demo.app\nimport demo.lib.compareTo\nfun Int.open() = Unit\nfun use() = \"x\".compareTo(\"y\").open()\n";
    returned_project_open(maven_fixture("r4builtin", &java, Some(&sources), kt));
}

#[test]
fn e2e_r4_returned_imported_factory_alias_keeps_the_earlier_answer() {
    let java = [
        ("demo/lib/ToolsKt.java", "package demo.lib; public class ToolsKt { public static Address makeAddress() { return null; } }"),
        DEMO_OPEN,
    ];
    let sources = [java[1], ("demo/lib/Tools.kt", "package demo.lib\nfun makeAddress(): demo.lib.Address = Address()\n")];
    let kt = "package demo.app\nimport demo.lib.makeAddress as make\nimport demo.lib.Address\nfun Address.open() = Unit\nfun use() = make().open()\n";
    returned_project_open(maven_fixture("r4factoryalias", &java, Some(&sources), kt));
}

#[test]
fn e2e_r4_returned_factory_overloads_keep_the_earlier_answer() {
    let java = [
        ("demo/lib/Factory.java", "package demo.lib; public class Factory { public demo.lib.Address make(String s) { return null; } public demo.lib.Other make(boolean b) { return null; } }"),
        DEMO_OPEN,
        ("demo/lib/Other.java", "package demo.lib; public class Other { public void open() {} }"),
    ];
    let sources = [java[1], java[2], ("demo/lib/Factory.kt", "package demo.lib\nclass Factory {\n    fun make(s: String): demo.lib.Address = TODO()\n    fun make(b: Boolean): demo.lib.Other = TODO()\n}\n")];
    let kt = "package demo.app\nimport demo.lib.Factory\nimport demo.lib.Address\nfun Address.open() = Unit\nfun use(factory: Factory) = factory.make(\"x\").open()\n";
    returned_project_open(maven_fixture("r4factoryoverloads", &java, Some(&sources), kt));
}

#[test]
fn e2e_r5_returned_member_keeps_the_project_extension() {
    let java = [DEMO_FACTORY,
        ("demo/lib/Address.java", "package demo.lib; public class Address { public void open(int port) {} }")];
    let kt = "package demo.app\nimport demo.lib.Factory\nimport demo.lib.Address\nfun Address.open() = Unit\nfun use(factory: Factory) = factory.make().open()\n";
    let fixture = maven_fixture("r5projectext", &java, Some(&java), kt).unwrap();
    std::fs::write(fixture.1.with_file_name("Other.kt"),
        "package demo.other\nimport demo.lib.Address\nfun Address.open() = Unit\n").unwrap();
    returned_project_open(Some(fixture));
}

#[test]
fn e2e_r5_returned_binary_field_keeps_the_earlier_answer() {
    let java = [DEMO_FACTORY,
        ("demo/lib/Address.java", "package demo.lib; public class Address { public int code; public int code() { return 0; } }")];
    for sources in [None, Some(java.as_slice())] {
        r5_java_fallback("r5field", &java, sources, "int n = factory.make().code;", "code;");
    }
}

#[test]
fn e2e_r5_returned_java_method_type_parameter_skips_comments() {
    let java = [
        ("demo/lib/Factory.java", "package demo.lib; import other.Address; public class Factory { public </* note */ Address> Address make(Address a) { return a; } }"),
        ("real/Address.java", "package real; public class Address { public void open() {} }"),
        ("other/Address.java", "package other; public class Address { public void open() {} }"),
    ];
    r5_java_fallback("r5generic", &java, Some(&java), "factory.make(new real.Address()).open();", "open();");
    let sources = [("demo/lib/Factory.kt", "package demo.lib\nimport other.Address\nclass Factory { fun </* note */ Address> make(value: Address): Address = value }"), java[1], java[2]];
    let kt = "package demo.app\nimport demo.lib.Factory\nimport real.Address\nfun use(factory: Factory, realAddress: Address) = factory.make(realAddress).open()\n";
    let (_f, file, mut h) = returned_harness(maven_fixture("r7generic", &java, Some(&sources), kt));
    r5_stays_at_use(&mut h, &file, "open()");
}

fn r5_java_fallback(name: &str, java: &[(&str, &str)], sources: Option<&[(&str, &str)]>, call: &str, needle: &str) {
    let source = format!("package demo.app;\nimport demo.lib.Factory;\nclass Use {{ void use(Factory factory) {{ {call} }} }}");
    let (_f, file, mut h) = returned_java_harness(name, java, sources, &source);
    r5_stays_at_use(&mut h, &file, needle);
}

fn returned_java_harness(name: &str, java: &[(&str, &str)], sources: Option<&[(&str, &str)]>, source: &str) -> (Fixture, PathBuf, Harness<'static, App>) {
    let fixture = maven_fixture(name, java, sources, "").unwrap();
    let file = fixture.1.with_file_name("Use.java");
    std::fs::write(&file, source).unwrap();
    let (f, _, h) = returned_harness(Some(fixture));
    (f, file, h)
}

fn r5_stays_at_use(h: &mut Harness<'static, App>, file: &Path, needle: &str) {
    goto_at(h, file, needle, 1);
    wait(h, "the lookup to finish", |a| a.fetches.started == a.fetches.ended.len() && !a.lib_reading());
    let t = tab(h);
    assert_eq!(t.path, file);
    assert_eq!(t.cursor, t.text.find(needle).unwrap() + 1);
    assert!(h.state().search.is_none());
}

#[test]
fn e2e_r5_returned_ambiguous_supertype_cannot_use_package_default() {
    let java = [
        ("demo/lib/Factory.java", "package demo.lib; public class Factory { public demo.lib.Outer.Address make() { return null; } }"),
        ("demo/lib/Base.java", "package demo.lib; public class Base { public void open() {} }"),
        ("demo/lib/Outer.java", "package demo.lib; public class Outer { public static class Base { public void open() {} } public static class Address extends Base {} }"),
    ];
    let sources = [java[0], ("demo/lib/Outer.kt", "package demo.lib\nopen class Base { fun open() {} }\nclass Outer {\n    open class Base { fun open() {} }\n    class Address : Base() {}\n}\n")];
    let kt = "package demo.app\nimport demo.lib.Factory\nfun use(factory: Factory) = factory.make().open()\n";
    let (_f, file, mut h) = returned_harness(maven_fixture("r5ambigsupers", &java, Some(&sources), kt));
    r5_stays_at_use(&mut h, &file, "open()");
}

#[test]
fn e2e_r5_unqualified_origin_keeps_the_implicit_receiver_answer() {
    let java = [
        ("demo/lib/Factory.java", "package demo.lib; public class Factory { public demo.lib.Real make() { return null; } }"),
        ("demo/lib/Real.java", "package demo.lib; public class Real { public void open() {} }"),
        ("decoy/Decoy.java", "package decoy; public class Decoy { public void open() {} }"),
        ("decoy/ToolsKt.java", "package decoy; public class ToolsKt { public static Decoy make() { return null; } }"),
    ];
    let sources = [java[0], java[1], java[2], ("decoy/Tools.kt", "package decoy\nfun make(): decoy.Decoy = Decoy()\n")];
    let kt = "package demo.app\nimport demo.lib.Factory\nimport decoy.make\nfun use(factory: Factory) = with(factory) { make().open() }\n";
    let (_f, file, mut h) = returned_harness(maven_fixture("r5implicit", &java, Some(&sources), kt));
    r5_stays_at_use(&mut h, &file, "open()");
}

#[test]
fn e2e_r5_ordinary_stub_reuses_its_text_after_a_retry() {
    let (f, _sdk, file) = sdk_fixture("r5stubretry", false).unwrap();
    std::fs::write(&file, "package demo.app\nimport android.content.Context\nfun use(ctx: Context) = ctx.getString(1)\n").unwrap();
    let tool = f.config.join("sdkmanager");
    let fail = |error| std::fs::write(&tool, format!("#!/bin/sh\necho '{error}' >&2\nexit 1\n")).unwrap();
    fail("offline");
    std::process::Command::new("chmod").arg("+x").arg(&tool).status().unwrap();
    unsafe { std::env::set_var("DROID_LITE_SDKMANAGER", &tool) };
    let mut h = f.harness();
    goto_at(&mut h, &file, "getString(1)", 1);
    wait(&mut h, "offline stub", |a| a.tabs[a.active].path.to_string_lossy().ends_with("Context.java (no source)"));
    let (path, original) = (tab(&h).path.clone(), tab(&h).text.clone());
    assert!(original.contains("getString(int p0)"));
    assert!(h.state().status.contains("offline"), "the reason is in the status, not the stub");
    let longer = "offline and the SDK repository is still unreachable";
    fail(longer);
    let a = h.state_mut();
    a.tabs[a.active].goto = Some(0); // the retry must move the cursor back to the method
    steps(&mut h, 2);
    assert_eq!(tab(&h).cursor, 0);
    for (_, at) in h.state_mut().fetches.ended.values_mut() {
        *at -= Duration::from_secs(601);
    }
    goto_at(&mut h, &file, "getString(1)", 1);
    wait(&mut h, "retried stub", |a| a.tabs[a.active].path == path);
    assert_eq!(h.state().fetches.started, 2);
    assert!(h.state().status.contains("still unreachable"));
    assert_eq!(tab(&h).text, original);
    // one stub text for every jump: the cursor is at the method again
    assert_eq!(tab(&h).cursor, original.find("getString(int p0)").unwrap());
}

#[test]
fn e2e_r5_returned_omitted_default_argument_keeps_the_earlier_answer() {
    let java = [("demo/lib/Factory.java", "package demo.lib; public class Factory { public Address make(int port) { return null; } }"), DEMO_OPEN];
    let sources = [("demo/lib/Factory.kt", "package demo.lib\nclass Factory { fun make(port: Int = 80): demo.lib.Address = TODO() }\n"), java[1]];
    let kt = "package demo.app\nimport demo.lib.Factory\nclass Project { fun open() = Unit }\nfun use(factory: Factory) = factory.make().open()\n";
    returned_project_open(maven_fixture("r5default", &java, Some(&sources), kt));
}

#[test]
fn e2e_r6_intermediate_extension_keeps_the_earlier_answer() {
    let java = [DEMO_FACTORY, DEMO_WRONG, DEMO_RIGHT,
        ("demo/lib/Address.java", "package demo.lib; public class Address { public demo.lib.Wrong step(int n) { return null; } }"),
        ("demo/ext/ToolsKt.java", "package demo.ext; public class ToolsKt { public static demo.lib.Right step(demo.lib.Address a, String s) { return null; } public static String toString(demo.lib.Address a) { return null; } }")];
    let sources = [java[0], java[1], java[2], java[3],
        ("demo/ext/Tools.kt", "package demo.ext\nimport demo.lib.Address\nfun Address.step(s: String): demo.lib.Right = TODO()\nfun Address.toString() = \"extension\"\n")];
    let kt = "package demo.app\nimport demo.lib.Factory\nimport demo.ext.step\nimport demo.ext.toString\nfun use(factory: Factory) = factory.make().step(\"x\").open()\nfun root(factory: Factory) = factory.make().toString()\n";
    let (_f, file, mut h) = returned_harness(maven_fixture("r6step", &java, Some(&sources), kt));
    r5_stays_at_use(&mut h, &file, "open()");
    r5_stays_at_use(&mut h, &file, "toString()");
}

#[test]
fn e2e_r6_inherited_extension_keeps_the_earlier_answer() {
    let java = [DEMO_FACTORY,
        ("demo/lib/Address.java", "package demo.lib; public class Address { public void open(int n) {} }")];
    for (name, usage, scope, needle, target) in [
        ("r6host", "class Use : Host() { fun use(factory: Factory) = factory.make().open() }",
            "open class Host { fun Address.open() {} }", "open()", "open() {}"),
        ("r7lambda", "fun use(factory: Factory) = with(Scope()) { factory.make().open(\"x\") }",
            "class Scope { fun Address.open(s: String) {} }", "open(\"x\")", "open(s: String)"),
    ] {
        let kt = format!("package demo.app\nimport demo.lib.Factory\n{usage}\n");
        let fixture = maven_fixture(name, &java, Some(&java), &kt).unwrap();
        let scope_file = fixture.1.with_file_name("Scope.kt");
        std::fs::write(&scope_file, format!("package demo.app\nimport demo.lib.Address\n{scope}\n")).unwrap();
        let (_f, file, mut h) = returned_harness(Some(fixture));
        goto_at(&mut h, &file, needle, 1);
        wait(&mut h, "project extension", |a| {
            let t = &a.tabs[a.active];
            t.path == scope_file && t.text[t.cursor..].starts_with(target)
        });
    }
}

#[test]
fn e2e_r6_qualified_head_can_be_a_java_field() {
    let java = [
        ("demo/Factory.java", "package demo; public class Factory { public static demo.lib.Wrong make() { return null; } }"),
        ("demo/lib/Holder.java", "package demo.lib; public class Holder { public RealFactory Factory; }"),
        ("demo/lib/RealFactory.java", "package demo.lib; public class RealFactory { public demo.lib.Right make() { return null; } }"),
        DEMO_WRONG, DEMO_RIGHT];
    let (_f, file, mut h) = returned_java_harness("r6head", &java, Some(&java),
        "package demo.app;\nimport demo.lib.Holder;\nclass Use { Holder demo; void use() { demo.Factory.make().open(); } }");
    r5_stays_at_use(&mut h, &file, "open();");
}

#[test]
fn e2e_r6_java_dotted_return_head_can_be_inherited() {
    for (name, head, tail, body, decoy) in [
        ("r6lowercase", "domain", "Address", "extends Base", ("domain/Address.java", "package domain; public class Address { public void open() {} }")),
        ("r5dotted", "Outer", "Inner", "extends Base", ("other/Outer.java", "package other; public class Outer { public static class Inner { public void open() {} } }")),
        ("r7samepackage", "domain", "Address", "", ("domain/Address.java", "package domain; public class Address { public void open() {} }")),
    ] {
        let import = if head == "Outer" { "import other.Outer;" } else { "" };
        let factory = format!("package demo.lib; {import} public class Factory {body} {{ public {head}.{tail} make() {{ return null; }} }}");
        let nested = format!("public static class {tail} {{ public void open() {{}} }}");
        let base = format!("package demo.lib; public class Base {{ public static class {head} {{ {nested} }} }}");
        let sibling = format!("package demo.lib; public class domain {{ {nested} }}");
        let declaring_head = if body.is_empty() { ("demo/lib/domain.java", sibling.as_str()) }
            else { ("demo/lib/Base.java", base.as_str()) };
        let java = [("demo/lib/Factory.java", factory.as_str()), declaring_head, decoy];
        r5_java_fallback(name, &java, Some(&java), "factory.make().open();", "open();");
    }
}

#[test]
fn e2e_r7_returned_smart_cast_keeps_the_earlier_answer() {
    let java = [DEMO_FACTORY, DEMO_OPEN,
        ("demo/lib/SpecialFactory.java", "package demo.lib; public class SpecialFactory extends Factory { public SpecialAddress make() { return null; } }"),
        ("demo/lib/SpecialAddress.java", "package demo.lib; public class SpecialAddress extends Address { public void open() {} }")];
    let kt = "package demo.app\nimport demo.lib.Factory\nimport demo.lib.SpecialFactory\nimport kotlin.contracts.*\n@OptIn(ExperimentalContracts::class)\nfun isSpecial(f: Factory): Boolean {\n    contract { returns(true) implies (f is SpecialFactory) }\n    return f is SpecialFactory\n}\nfun direct(factory: Factory) { if (factory is SpecialFactory) factory.make().open() /* direct */ }\nfun use(factory: Factory) { if (isSpecial(factory)) factory.make().open() /* predicate */ }\nfun guard(factory: Factory) {\n    if (!isSpecial(factory)) return\n    factory.make().open() /* guard */\n}\n";
    let (_f, file, mut h) = returned_harness(maven_fixture("r7smartcast", &java, Some(&java), kt));
    for site in ["open() /* direct */", "open() /* predicate */", "open() /* guard */"] {
        r5_stays_at_use(&mut h, &file, site);
    }
}

#[test]
fn e2e_r8_returned_java_members_keep_the_earlier_answer() {
    let java = [
        ("demo/lib/Factory.java", "package demo.lib; public class Factory { public demo.lib.Address make() { return null; } public static demo.lib.Plain makeAddress() { return null; } public demo.lib.Plain plain() { return null; } public static class ModeFactory { public demo.lib.Mode make() { return null; } } }"),
        ("demo/lib/Mode.java", "package demo.lib; public enum Mode { ON; public int ordinal(int ignored) { return 0; } }"),
        ("demo/lib/Address.java", "package demo.lib; public class Address { public String open() { return \"\"; } public void open(boolean flag) {} }"),
        ("demo/lib/Plain.java", "package demo.lib; public class Plain { public void resolve(String link) {} }")];
    let sources = [java[0], java[1],
        ("demo/lib/Address.kt", "package demo.lib\nclass Address {\n    @get:JvmName(\"open\") val label: String = \"\"\n    fun open(flag: Boolean) {}\n}\n"), java[3]];
    let (_f, file, mut h) = returned_java_harness("r8javamembers", &java, Some(&sources),
        "package demo.app;\nimport demo.lib.Factory;\nimport demo.lib.Factory.ModeFactory;\nclass Use {\nvoid useMode(ModeFactory factory) { factory.make().ordinal(); }\nvoid use(Factory factory) {\n    factory.make().open();\n    factory.make().open(true);\n    factory.plain().resolve();\n    demo.lib.Factory.makeAddress().resolve(\"x\");\n} }");
    for call in ["ordinal();", "open();", "open(true);", "resolve();", "resolve(\"x\");"] {
        r5_stays_at_use(&mut h, &file, call);
    }
}

#[test]
fn e2e_r7_returned_property_opens_the_java_getter() {
    let java = [DEMO_FACTORY, ("demo/lib/Address.java", "package demo.lib; public class Address { public String getLabel() { return null; } public String label() { return null; } }")];
    let kt = "package demo.app\nimport demo.lib.Factory\nfun use(factory: Factory) = factory.make().label\n";
    for sources in [Some(java.as_slice()), None] {
        let (_f, file, mut h) = returned_harness(maven_fixture("r7getter", &java, sources, kt));
        goto_at(&mut h, &file, "label", 1);
        wait(&mut h, "Address", |a| a.tabs[a.active].path != file);
        assert!(tab(&h).text[tab(&h).cursor..].starts_with("getLabel()"));
    }
}

#[test]
fn e2e_r6_binary_overloads_are_listed() {
    for (name, overload, signature) in [
        ("r6package", "void open(String x) {}", "open(String p0)"),
        ("r4varargs", "public void open(String... xs) {}", "open(String[] p0)"),
    ] {
        let address = format!("package demo.lib; public class Address {{ public void open(Object x) {{}} {overload} }}");
        let java = [DEMO_FACTORY, ("demo/lib/Address.java", &address)];
        let (_f, file, mut h) = returned_java_harness(name, &java, None,
            "package demo.lib;\nimport demo.lib.Factory;\nclass Use { void use(Factory factory) { factory.make().open(\"x\"); } }");
        let hits = returned_choices(&mut h, &file, "open(\"x\")").to_vec();
        for signature in ["open(Object p0)", signature] {
            assert!(hits.iter().any(|hit|
                hit.path.to_string_lossy().ends_with("Address.java (return chain)")
                    && h.state().fetches.chain_stubs[&hit.path][hit.offset..].starts_with(signature)));
        }
        // chosen: no file has that entry, so the stub opens, read-only, at the overload
        let i = hits.iter().position(|hit| h.state().fetches.chain_stubs[&hit.path][hit.offset..].starts_with(signature)).unwrap();
        h.state_mut().search.as_mut().unwrap().selected = i;
        key(&mut h, Modifiers::NONE, Key::Enter);
        wait(&mut h, "the chosen stub", |a| a.tabs[a.active].path.to_string_lossy().ends_with("Address.java (return chain)"));
        steps(&mut h, 2);
        assert!(tab(&h).readonly);
        assert!(tab(&h).text[tab(&h).cursor..].starts_with(signature), "{}", &tab(&h).text[tab(&h).cursor..]);
    }
}

#[test]
fn e2e_r6_ordinary_and_chain_jumps_use_the_open_stub_offsets() {
    let java = [DEMO_FACTORY,
        ("demo/lib/Address.java", "package demo.lib; public class Address { void helper() {} public void open() {} }")];
    let kt = "package demo.app\nimport demo.lib.Address\nimport demo.lib.Factory\nfun use(address: Address, factory: Factory) {\n    factory.make().open()\n    address.open()\n}\n";
    let chain = "open()\n    address";
    let ordinary = "open()\n}";
    for (cached, calls) in [
        (None, [chain, ordinary]),
        (None, [ordinary, chain]),
        (Some(&java[..1]), [ordinary, chain]),
    ] {
        let (_f, file, mut h) = returned_harness(maven_fixture_with("r6stub", &java, None, kt, false, cached));
        for needle in calls {
            let suffix = if needle == chain { "Address.java (return chain)" } else { "Address.java (no source)" };
            goto_at(&mut h, &file, needle, 1);
            wait(&mut h, "Address stub", |a| a.tabs[a.active].path.to_string_lossy().ends_with(suffix));
            assert!(tab(&h).text[tab(&h).cursor..].starts_with("open()"));
            assert_eq!(tab(&h).text.contains("helper()"), needle == chain);
        }
        assert_eq!(h.state().tabs.iter().filter(|t| t.path.to_string_lossy().contains("!/demo/lib/Address.java (")).count(), 2);
    }
}

#[test]
fn e2e_r9_returned_supertype_keeps_the_whole_qualified_name() {
    let java = [DEMO_FACTORY,
        ("demo/lib/Address.java", "package demo.lib; public class Address extends Outer . Actual {}"),
        ("demo/lib/Outer.java", "package demo.lib; public class Outer { public void open() {} public static class Actual { public void open() {} } }")];
    let kt = "package demo.app\nimport demo.lib.Factory\nfun use(factory: Factory) = factory.make().open()\n";
    let (_f, file, mut h) = returned_harness(maven_fixture("r9super", &java, Some(&java), kt));
    goto_at(&mut h, &file, "open()", 1);
    wait(&mut h, "inherited member", |a| a.tabs[a.active].path != file);
    assert!(tab(&h).path.to_string_lossy().ends_with("!/demo/lib/Outer.java"));
    assert_eq!(tab(&h).cursor, java[2].1.rfind("open()").unwrap());
}

#[test]
fn e2e_r9_returned_incomplete_member_scan_keeps_the_earlier_answer() {
    let java = [DEMO_FACTORY,
        ("demo/lib/Address.java", "package demo.lib; import java.lang.annotation.*; @Target(ElementType.TYPE_USE) @interface Mark {} public class Address { public String @Mark [] open(String s) { return null; } public int open(Object o) { return 0; } }")];
    let cached = [java[0], (java[1].0, "package demo.lib; public class Address { public int open(Object o) { return 0; } }")];
    for sources in [&java, &cached] {
        r5_java_fallback("r9missedoverload", &java, Some(sources), "factory.make().open(\"x\");", "open(\"x\");");
    }
}

#[test]
fn e2e_r9_returned_inherited_callable_property_keeps_the_earlier_answer() {
    let java = [DEMO_FACTORY,
        ("demo/lib/Base.java", "package demo.lib; public class Base { public Runnable getDispatch() { return null; } }"),
        ("demo/lib/Address.java", "package demo.lib; public class Address extends Base { public void dispatch(String s) {} }")];
    let sources = [java[0],
        ("demo/lib/Base.kt", "package demo.lib\nopen class Base { val dispatch: (Int) -> Unit = {} }"),
        ("demo/lib/Address.kt", "package demo.lib\nclass Address : Base() { fun dispatch(s: String) {} }")];
    let kt = "package demo.app\nimport demo.lib.Factory\nfun use(factory: Factory) = factory.make().dispatch(1)\n";
    let (_f, file, mut h) = returned_harness(maven_fixture("r9callable", &java, Some(&sources), kt));
    r5_stays_at_use(&mut h, &file, "dispatch(1)");
}

#[test]
fn e2e_r9_returned_custom_facade_keeps_the_earlier_answer() {
    let star = "package demo.app\nimport ext.*";
    for (annotation, package, arg) in [("@kotlin.Metadata(k=2)", star, "1"),
        ("@kotlin.Metadata(k=5)", "package ext", "1"), ("", star, "1"),
        ("@kotlin.Metadata(k=1)", star, "\"x\"")]
    {
        let extra = format!("package ext; {annotation} public class Extra {{ public static void open(demo.lib.Address a, int n) {{}} }}");
        let java = [DEMO_FACTORY,
            ("demo/lib/Address.java", "package demo.lib; public class Address { public void open(String s) {} }"),
            ("ext/Extra.java", extra.as_str()),
            ("kotlin/Metadata.java", "package kotlin; public @interface Metadata { int k() default 1; }")];
        let kt = format!("{package}\nimport demo.lib.Factory\nfun use(factory: Factory) = factory.make().open({arg})\n");
        let (_f, file, mut h) = returned_harness(maven_fixture("r9facade", &java, None, &kt));
        if arg == "1" {
            r5_stays_at_use(&mut h, &file, "open(1)");
        } else {
            goto_at(&mut h, &file, "open(\"x\")", 1);
            wait(&mut h, "Address stub", |a| a.tabs[a.active].path.to_string_lossy().ends_with("Address.java (return chain)"));
            assert!(tab(&h).text[tab(&h).cursor..].starts_with("open(String p0)"));
        }
    }
}

#[test]
fn e2e_r9_goto_before_the_file_pass_asks_the_worker_for_the_chain() {
    let java = [("demo/web/Address.java", ADDRESS_JAVA), ("demo/web/FactoriesKt.java", FACTORIES_JAVA)];
    let sources = [("demo/web/Address.kt", ADDRESS_KT), ("demo/web/Factories.kt", FACTORIES_KT)];
    let (_f, file, mut h) = returned_harness(maven_fixture("r9worker", &java, Some(&sources), ADDRESS_USE));
    goto_at(&mut h, &file, "resolve(url)\n", 1);
    wait(&mut h, "Address.kt", |a| a.tabs[a.active].path != file);
    open(&mut h, &file);
    place_cursor(&mut h, "resolve(url)\n", 1);
    // a new revision: the file pass has not run, so the worker answers this one name
    let a = h.state_mut();
    a.tabs[a.active].rev = new_rev();
    a.goto_definition();
    assert!(a.goto_pending.is_some());
    wait(&mut h, "Address.kt", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/web/Address.kt"));
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("resolve(link: String)"), "{}", h.state().status);
}

#[test]
fn e2e_r9_returned_static_factory_keeps_the_earlier_answer() {
    let java = [("demo/lib/Factory.java", "package demo.lib; public class Factory { public static demo.lib.Address make() { return null; } }"), DEMO_OPEN];
    r5_java_fallback("r9statictype", &java, Some(&java), "Factory.make().open();", "open();");
}

#[test]
fn e2e_r10_imported_value_shadows_the_package_head() {
    let java = [DEMO_RIGHT, DEMO_WRONG,
        ("tools/ToolsKt.java", "package tools; public class ToolsKt { public static demo.lib.Wrong make() { return null; } }"),
        ("settings/SettingsKt.java", "package settings; public class SettingsKt { public static Tools getTools() { return null; } }"),
        ("settings/Tools.java", "package settings; public class Tools { public demo.lib.Right make() { return null; } }")];
    let sources = [java[0], java[1],
        ("tools/Tools.kt", "package tools\nfun make(): demo.lib.Wrong = TODO()"),
        ("settings/Settings.kt", "package settings\nobject Tools { fun make(): demo.lib.Right = TODO() }\nval tools = Tools")];
    for import in ["settings.tools", "settings.*"] {
        let kt = format!("package demo.app\nimport {import}\nfun use() = tools.make().open()");
        let (f, file) = two_lib_fixture_with_sources("r10head", &java, &sources, &["settings/", "demo/lib/Right"], &kt).unwrap();
        let mut h = f.harness();
        wait(&mut h, "both libraries", |a| a.libs.artifacts == 2);
        r5_stays_at_use(&mut h, &file, "open()");
    }
}

#[test]
fn e2e_r10_binary_extension_uses_the_kotlin_name() {
    // Package metadata for an extension named open, compiled under the JVM name openInt.
    let metadata = ("kotlin/Metadata.java", "package kotlin; public @interface Metadata { int k(); String[] d1(); String[] d2(); }");
    let facade = ("ext/ToolsKt.java", r#"package ext; @kotlin.Metadata(k=2, d1={"\000\002\012\000\032\011\020\000\052\000\242\006\002\010\001"}, d2={"open", "openInt"}) public class ToolsKt { public static void openInt(demo.lib.Address a, int n) {} }"#);
    let mut java = [DEMO_FACTORY, metadata, facade,
        ("demo/lib/Base.java", "package demo.lib; public class Base {}"),
        ("demo/lib/Address.java", "package demo.lib; public class Address extends Base { public void open(String s) {} }")];
    let kt = "package demo.app\nimport ext.*\nimport demo.lib.Factory\nfun use(factory: Factory) = factory.make().open(1)";
    for key in ["open", "?demo.lib.Base"] {
        let (_f, file, mut h) = returned_harness(maven_fixture("r10metadata", &java, None, kt));
        assert!(h.state().libs.competing_packages(key).any(|p| p == "ext"));
        r5_stays_at_use(&mut h, &file, "open(1)");
        java[2].1 = "package ext; public class ToolsKt { public static void openInt(demo.lib.Base a, int n) {} }";
    }
}

#[test]
fn e2e_r10_nested_supertype_keeps_the_earlier_answer() {
    let java = [
        ("demo/lib/Factory.java", "package demo.lib; public class Factory { public demo.lib.Outer.Child make() { return null; } }"),
        ("demo/lib/Outer.java", "package demo.lib; import wrong.Base; public class Outer extends real.Host { public static class Child extends Base {} }"),
        ("real/Host.java", "package real; public class Host { public static class Base { public void open(int n) {} } }"),
        ("wrong/Base.java", "package wrong; public class Base { public void open(String s) {} }")];
    r5_java_fallback("r10nested", &java, Some(&java), "factory.make().open(1);", "open(1);");
}

#[test]
fn e2e_r10_parenthesized_refinement_keeps_the_earlier_answer() {
    let java = [DEMO_FACTORY,
        ("demo/lib/Address.java", "package demo.lib; public class Address { public void open(String s) {} }"),
        ("demo/lib/SpecialFactory.java", "package demo.lib; public class SpecialFactory extends Factory { public SpecialAddress make() { return null; } }"),
        ("demo/lib/SpecialAddress.java", "package demo.lib; public class SpecialAddress extends Address { public void open(int n) {} }")];
    let kt = "package demo.app\nimport demo.lib.Factory\nimport demo.lib.SpecialFactory\nfun use(factory: Factory) = when { (factory) is SpecialFactory -> factory.make().open(1); else -> Unit }";
    let (_f, file, mut h) = returned_harness(maven_fixture("r10refine", &java, Some(&java), kt));
    r5_stays_at_use(&mut h, &file, "open(1)");
}

#[test]
fn e2e_r10_stale_source_return_keeps_the_earlier_answer() {
    let java = [("demo/lib/Factory.java", "package demo.lib; public class Factory { public demo.lib.Right make() { return null; } }"), DEMO_RIGHT, DEMO_WRONG];
    let sources = [(java[0].0, "package demo.lib; public class Factory { public demo.lib.Wrong make() { return null; } }"), java[1], java[2]];
    r5_java_fallback("r10stale", &java, Some(&sources), "factory.make().open();", "open();");
}

#[test]
fn e2e_r10_pending_index_edit_waits_for_the_worker() {
    let f = Fixture::create("r10queued", false);
    let file = f.path("app/src/main/java/com/demo/ui/Use.kt");
    let types = file.with_file_name("Types.kt");
    std::fs::write(&file, "class Other { fun ping() {} }\nfun use(a: NewA) { a.ping() }").unwrap();
    std::fs::write(&types, "class OldA { fun ping() {} }").unwrap();
    let mut h = f.harness();
    open(&mut h, &types);
    open(&mut h, &file);
    place_cursor(&mut h, "a.ping()", 2);
    let index = h.state().index.clone();
    let reader = index.read();
    let a = h.state_mut();
    let edited = a.tabs.iter_mut().find(|t| t.path == types).unwrap();
    edited.text = edited.text.replace("OldA", "NewA");
    edited.mark_edited();
    a.tabs[a.active].rev = new_rev();
    a.goto_definition();
    assert!(a.goto_pending.is_some());
    drop(reader);
    wait(&mut h, "renamed type's member", |a| a.tabs[a.active].path == types);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("ping() {}"));
}

#[test]
fn e2e_r10_ordinary_jump_keeps_type_annotation_parser_behavior() {
    let java = [
        ("demo/lib/Mark.java", "package demo.lib; import java.lang.annotation.*; @Target(ElementType.TYPE_USE) @Retention(RetentionPolicy.RUNTIME) public @interface Mark {}"),
        ("demo/lib/Api.java", "package demo.lib; public class Api { public @Mark String label() { return null; } }")];
    let kt = "package demo.app\nimport demo.lib.Api\nfun use(api: Api) = api.label()";
    let (f, file, mut h) = returned_harness(maven_fixture("r10annotation", &java, None, kt));
    let jar = f.config.join("gradle-home/caches/modules-2/files-2.1/demo.lib/geo/1.0/aaa/geo-1.0.jar");
    let bytes = crate::libsrc::class_bytes(&jar, "demo/lib/Api.class").unwrap();
    assert!(crate::classfile::parse(&bytes).is_none());
    assert!(crate::classfile::parse_chain(&bytes).is_some());
    assert_eq!(h.state().libs.named("Api").count(), 0);
    r5_stays_at_use(&mut h, &file, "label()");
}

#[test]
fn e2e_r10_unqualified_origin_and_property_receiver_keep_the_earlier_answer() {
    let java = [DEMO_FACTORY,
        ("demo/lib/Address.java", "package demo.lib; public class Address { public void open() {} public int getPort() { return 0; } }"),
        ("demo/lib/ToolsKt.java", "package demo.lib; public class ToolsKt { public static Address makeAddress() { return null; } }")];
    let sources = [java[0], java[1], ("demo/lib/Tools.kt", "package demo.lib\nfun makeAddress(): demo.lib.Address = TODO()")];
    let kt = "package demo.app\nimport demo.lib.Factory\nimport demo.lib.makeAddress\nfun first() = makeAddress().open()\nfun second(factory: Factory) = factory.make().port.toString()";
    let (_f, file, mut h) = returned_harness(maven_fixture("r10minor", &java, Some(&sources), kt));
    for needle in ["open()", "port.toString()"] {
        r5_stays_at_use(&mut h, &file, needle);
    }
}

/// A jump that must keep the earlier answer: the project declaration in `other` (`(name, text)`)
/// opens, not the library's member.
fn returned_opens_project(name: &str, java: &[(&str, &str)], kt: &str, other: (&str, &str), needle: &str) {
    let fixture = maven_fixture(name, java, Some(java), kt).unwrap();
    let decl = fixture.1.with_file_name(other.0);
    std::fs::write(&decl, other.1).unwrap();
    let (_f, file, mut h) = returned_harness(Some(fixture));
    goto_at(&mut h, &file, needle, 1);
    wait(&mut h, "the project declaration", |a| a.tabs[a.active].path == decl);
}

#[test]
fn e2e_returned_member_extension_of_an_implicit_receiver_keeps_the_project_answer() {
    let java = [DEMO_FACTORY, ("demo/lib/Address.java", "package demo.lib; public class Address { public void open(String s) {} }")];
    let kt = "package demo.app\nimport demo.lib.Factory\nfun Scope.use(factory: Factory) {\n    factory.make().open(1)\n}\n";
    let scope = "package demo.app\nimport demo.lib.Address\nclass Scope {\n    fun Address.open(n: Int) {}\n}\n";
    returned_opens_project("rmext", &java, kt, ("Scope.kt", scope), "open(1)");
}

#[test]
fn e2e_returned_local_after_a_project_call_on_it_keeps_the_project_answer() {
    let java = [DEMO_FACTORY, ("demo/lib/Address.java", "package demo.lib; public class Address { public void open(String s) {} }")];
    let kt = "package demo.app\nimport demo.lib.Factory\nfun use(factory: Factory) {\n    val a = factory.make()\n    a.ensureSpecial()\n    a.open(1)\n}\n";
    let special = "package demo.app\nimport demo.lib.Address\nclass SpecialAddress : Address() {\n    fun open(n: Int) {}\n}\nfun Address.ensureSpecial() {}\n";
    returned_opens_project("rcontract", &java, kt, ("Special.kt", special), "open(1)");
}

#[test]
fn e2e_returned_binary_nullable_return_keeps_the_earlier_answer() {
    for (name, ann) in [("rbinnull", "@demo.ann.Nullable "), ("rbinsure", "")] {
        let factory = format!("package demo.lib; public class Factory {{ public {ann}demo.lib.Address make() {{ return null; }} }}");
        let java = [("demo/lib/Factory.java", factory.as_str()), DEMO_OPEN,
            ("demo/ann/Nullable.java", "package demo.ann; public @interface Nullable {}")];
        let kt = "package demo.app\nimport demo.lib.Factory\nfun use(factory: Factory) = factory.make().open()\n";
        let (_f, file, mut h) = returned_harness(maven_fixture(name, &java, None, kt));
        if ann.is_empty() {
            goto_at(&mut h, &file, "open()", 1);
            wait(&mut h, "Address stub", |a| a.tabs[a.active].path.to_string_lossy().ends_with("Address.java (return chain)"));
        } else {
            r5_stays_at_use(&mut h, &file, "open()");
        }
    }
}

#[test]
fn e2e_returned_local_after_a_call_of_a_plain_project_member_name_still_jumps() {
    let java = [DEMO_FACTORY, ("demo/lib/Address.java", "package demo.lib; public class Address { public void open() {} public void close() {} }")];
    let kt = "package demo.app\nimport demo.lib.Factory\nclass Other { fun close() {} }\nfun use(factory: Factory) {\n    val a = factory.make()\n    a.close()\n    a.open()\n}\n";
    let (_f, file, mut h) = returned_harness(maven_fixture("rplainclose", &java, None, kt));
    goto_at(&mut h, &file, "open()\n", 1);
    wait(&mut h, "Address stub", |a| a.tabs[a.active].path.to_string_lossy().ends_with("Address.java (return chain)"));
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("open()"), "{}", h.state().status);
}

/// A jump on `needle` that must not follow the library call: wherever it goes, not into the
/// returned class's stub.
fn returned_no_chain(name: &str, java: &[(&str, &str)], kt: &str, needle: &str) {
    let (_f, file, mut h) = returned_harness(maven_fixture(name, java, None, kt));
    goto_at(&mut h, &file, needle, 1);
    wait(&mut h, "the lookup to finish", |a| a.fetches.started == a.fetches.ended.len() && !a.lib_reading());
    steps(&mut h, 3);
    assert!(!tab(&h).path.to_string_lossy().ends_with("(return chain)"), "{name}: {}", h.state().status);
}

fn returned_chain_jumps(name: &str, java: &[(&str, &str)], kt: &str, needle: &str) {
    let (_f, file, mut h) = returned_harness(maven_fixture(name, java, None, kt));
    goto_at(&mut h, &file, needle, 1);
    wait(&mut h, "Address stub", |a| a.tabs[a.active].path.to_string_lossy().ends_with("Address.java (return chain)"));
}

#[test]
fn e2e_returned_inside_a_lambda_keeps_the_earlier_answer_but_a_block_still_jumps() {
    let java = [DEMO_FACTORY, DEMO_OPEN];
    let kt = |body: &str| format!("package demo.app\nimport demo.lib.Factory\nfun use(factory: Factory) {{\n    {body}\n}}\n");
    // a lambda's receiver or `it` may give the member another meaning
    returned_no_chain("rlambda", &java, &kt("listOf(1).forEach { factory.make().open() }"), "open()");
    returned_chain_jumps("rifblock", &java, &kt("if (true) { factory.make().open() }"), "open()");
}

#[test]
fn e2e_returned_in_a_class_with_a_supertype_keeps_the_earlier_answer() {
    let java = [DEMO_FACTORY, DEMO_OPEN];
    let kt = |sup: &str| format!("package demo.app\nimport demo.lib.Factory\nclass User{sup} {{\n    fun use(factory: Factory) = factory.make().open()\n}}\n");
    // an inherited member extension may be the one called
    returned_no_chain("rsuper", &java, &kt(" : Runnable"), "open()");
    returned_chain_jumps("rnosuper", &java, &kt(""), "open()");
}

#[test]
fn e2e_returned_local_extension_function_keeps_the_earlier_answer() {
    let java = [DEMO_FACTORY, ("demo/lib/Address.java", "package demo.lib; public class Address { public void open(String s) {} }")];
    let kt = |ext: &str| format!("package demo.app\nimport demo.lib.Factory\nimport demo.lib.Address\nfun use(factory: Factory) {{\n{ext}    factory.make().open(1)\n}}\n");
    returned_no_chain("rlocalext", &java, &kt("    fun Address.open(n: Int) {}\n"), "open(1)");
    returned_chain_jumps("rnolocalext", &java, &kt(""), "open(1)");
}

#[test]
fn e2e_returned_member_named_like_a_scope_function_keeps_the_earlier_answer() {
    let java = [DEMO_FACTORY, ("demo/lib/Address.java", "package demo.lib; public class Address { public void run(int n) {} public void open(int n) {} }")];
    let kt = |m: &str| format!("package demo.app\nimport demo.lib.Factory\nfun use(factory: Factory) = factory.make().{m}(1)\n");
    // `run` may be the standard library's scope function
    returned_no_chain("rscopefn", &java, &kt("run"), "run(1)");
    returned_chain_jumps("rnoscopefn", &java, &kt("open"), "open(1)");
}

#[test]
fn e2e_returned_typed_local_keeps_its_declared_type() {
    let java = [DEMO_FACTORY, DEMO_OPEN];
    let kt = |ty: &str| format!("package demo.app\nimport demo.lib.Factory\nfun use(factory: Factory) {{\n    val a{ty} = factory.make()\n    a.open()\n}}\n");
    // the declared type wins over the call's, even when the resolver cannot read it
    returned_no_chain("rtyped", &java, &kt(": Wider"), "open()");
    returned_chain_jumps("rnottyped", &java, &kt(""), "open()");
}

#[test]
fn e2e_returned_var_and_safe_call_keep_the_earlier_answer() {
    let java = [DEMO_FACTORY, DEMO_OPEN];
    let kt = |param: &str, local: &str| format!("package demo.app\nimport demo.lib.Factory\nfun use(factory: Factory{param}) {{\n    {local}\n    a.open()\n}}\n");
    // a `var` can be set again before the use
    returned_no_chain("rvar", &java, &kt("", "var a = factory.make()"), "open()");
    // a link reached by `?.` is not taken as sure
    let safe = "package demo.app\nimport demo.lib.Factory\nfun use(factory: Factory?) = factory?.make().open()\n";
    returned_no_chain("rsafe", &java, safe, "open()");
}

#[test]
fn e2e_returned_find_references_before_the_file_pass_keeps_the_resolver_answer() {
    let java = [("demo/web/Address.java", ADDRESS_JAVA), ("demo/web/FactoriesKt.java", FACTORIES_JAVA)];
    let sources = [("demo/web/Address.kt", ADDRESS_KT), ("demo/web/Factories.kt", FACTORIES_KT)];
    let (_f, file, mut h) = returned_harness(maven_fixture("rrefsworker", &java, Some(&sources), ADDRESS_USE));
    goto_at(&mut h, &file, "resolve(url)\n", 1);
    wait(&mut h, "Address.kt", |a| a.tabs[a.active].path != file);
    open(&mut h, &file);
    place_cursor(&mut h, "resolve(url)\n", 1);
    // a new revision: the worker answers this one name, as Find usages asks (no return chain)
    let ctx = h.ctx.clone();
    let a = h.state_mut();
    a.tabs[a.active].rev = new_rev();
    a.find_references(&ctx);
    assert!(a.goto_pending.is_some());
    wait(&mut h, "references", |a| a.goto_pending.is_none() && a.find_rx.is_none());
    assert!(!h.state().found_title.contains("(library)"), "{}", h.state().found_title);
}

#[test]
fn e2e_search_everywhere_lists_a_recent_file_first_but_go_to_file_keeps_its_order() {
    // Android Studio's All tab puts the recent files that match above the other results, except
    // the file in the editor (`RecentFilesSEContributor`, `search.everywhere.recent.at.top` on)
    let f = Fixture::new("recenttop");
    let mut h = f.harness();
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    let list = |h: &mut Harness<'static, App>, mods, k| {
        key(h, mods, k);
        type_text(h, "User");
        let s = h.state().search.as_ref().unwrap();
        let v: Vec<_> = s.hits.iter().map(|x| (x.name.clone(), x.path.clone())).collect();
        key(h, Modifiers::NONE, Key::Escape);
        v
    };
    let everywhere = (Modifiers::COMMAND, Key::Num3);
    let file = (Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    let files_before = list(&mut h, file.0, file.1);
    let before = list(&mut h, everywhere.0, everywhere.1);
    assert_ne!(before[0], ("UserCard.kt".into(), card.clone()), "{before:?}");
    // UserCard.kt is recent; User.kt is in the editor
    h.state_mut().open_file(&card, None);
    steps(&mut h, 2);
    h.state_mut().open_file(&user, None);
    steps(&mut h, 2);
    let after = list(&mut h, everywhere.0, everywhere.1);
    assert_eq!(after[0], ("UserCard.kt".into(), card.clone()), "{after:?}");
    // the file in the editor is not lifted with it: the rest keeps the earlier first hit
    assert_eq!(after[1], before[0], "{after:?}");
    // in the recent group the better match first, before the newer one (UserCard.kt)
    h.state_mut().open_file(&card, None);
    steps(&mut h, 2);
    h.state_mut().open_file(&f.path("build.gradle.kts"), None);
    steps(&mut h, 2);
    assert_eq!(h.state().recent[1..3], [card.clone(), user.clone()]);
    let v = list(&mut h, everywhere.0, everywhere.1);
    assert_eq!(v[..2], [("User.kt".into(), user.clone()), ("UserCard.kt".into(), card.clone())], "{v:?}");
    // the recent file is listed once
    assert_eq!(after.iter().filter(|x| x.1 == card && x.0 == "UserCard.kt").count(), 1);
    // Go to File has no recent part
    assert_eq!(list(&mut h, file.0, file.1), files_before);
}

#[test]
fn e2e_recent_files_are_kept_across_restarts_per_project() {
    // Android Studio keeps a project's editor history (Recent Files) when the IDE starts again
    let f = Fixture::new("recentkeep");
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    let user = f.path("app/src/main/java/com/demo/data/User.kt");
    let gradle = f.path("build.gradle.kts");
    let gone = f.path("app/src/main/java/com/demo/Gone.kt");
    std::fs::write(&gone, "package com.demo\nclass Gone\n").unwrap();
    {
        let mut h = f.harness();
        for p in [&gone, &card, &gradle, &user] {
            open(&mut h, p);
        }
        // a closed tab stays recent; a file shown again goes to the top
        for p in [&gone, &card] {
            let i = h.state().tabs.iter().position(|t| t.path == *p).unwrap();
            h.state_mut().close_tab(i);
        }
        open(&mut h, &gradle);
        let want = [gradle.clone(), user.clone(), card.clone(), gone.clone()];
        assert_eq!(h.state().recent, want);
        h.state_mut().save_session(true);
    }
    std::fs::remove_file(&gone).unwrap();
    let mut h = f.harness();
    wait(&mut h, "session", |a| a.tabs.len() == 2);
    // the saved order, not the order the tabs opened in; the deleted file is not listed
    assert_eq!(h.state().recent, [gradle.clone(), user.clone(), card.clone()]);
    // a library file is kept while its archive is there; at most 50 are kept
    std::fs::write(f.path("Wq.jar"), "").unwrap();
    let (lib, lib_gone) = (f.path("Wq.jar!/a/Qz.kt"), f.path("gone.jar!/a/Qzz.kt"));
    let many: Vec<PathBuf> = (0..60)
        .map(|i| {
            let p = f.path(&format!("app/n{i}.txt"));
            std::fs::write(&p, "x\n").unwrap();
            p
        })
        .collect();
    h.state_mut().recent = [lib.clone(), lib_gone].into_iter().chain(many.clone()).collect();
    h.state_mut().save_session(true);
    drop(h);
    // a file opened at the start (`DROID_LITE_OPEN`) goes on top of the saved list
    // SAFETY: the SERIAL lock is held (the fixture), so no other test reads the environment.
    unsafe { std::env::set_var("DROID_LITE_OPEN", &card) };
    let mut h = f.harness();
    unsafe { std::env::remove_var("DROID_LITE_OPEN") };
    wait(&mut h, "ready", |a| a.indexing.is_none() && a.project.is_some());
    let want: Vec<PathBuf> = [card.clone(), lib].into_iter().chain(many[..48].iter().cloned()).collect();
    assert_eq!(h.state().recent, want);
    // each project has its own list, also when the switch comes within a second of a change
    let a = f.root.clone();
    let b = other_project("recentkeep");
    let b_kt = b.join("app/src/main/java/b/B.kt");
    let ctx = h.ctx.clone();
    let switch = |h: &mut Harness<'static, App>, to: &Path| {
        h.state_mut().open_project(to, &ctx);
        wait(h, "switch", |s| {
            s.indexing.is_none() && s.project.as_ref().is_some_and(|p| p.root == to)
        });
    };
    switch(&mut h, &b);
    assert!(h.state().recent.is_empty(), "{:?}", h.state().recent);
    open(&mut h, &b_kt);
    switch(&mut h, &a);
    assert_eq!(h.state().recent, want);
    switch(&mut h, &b);
    assert_eq!(h.state().recent, [b_kt]);
}

#[test]
fn e2e_search_everywhere_a_recent_file_keeps_the_automatic_library_hits() {
    let java = [("demo/geo/ZqFlint.java", "package demo.geo; public class ZqFlint {}")];
    let (f, _, mut h) = returned_harness(maven_fixture("recentlib", &java, None, ""));
    let path = f.config.join("ZqFlint.kt");
    std::fs::write(&path, "").unwrap();
    h.state_mut().recent.insert(0, path);
    let hits = h.state().goto_hits(SearchKind::Everywhere, "ZqFlint", &mut Wide::default());
    assert_eq!(hits.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(), ["ZqFlint.kt", "ZqFlint"]);
}

#[test]
fn e2e_search_everywhere_recent_files_keep_the_history_order_and_the_limits() {
    let f = Fixture::new("recentorder");
    let dir = "app/src/main/java/com/demo/zq";
    std::fs::create_dir_all(f.path(dir)).unwrap();
    for n in ["Qa1", "Qa2"].iter().map(|s| s.to_string()).chain((0..35).map(|i| format!("Zq{i:02}"))) {
        std::fs::write(f.path(&format!("{dir}/{n}.kt")), "").unwrap();
    }
    let mut h = f.harness();
    let list = |h: &mut Harness<'static, App>, q: &str| {
        key(h, Modifiers::COMMAND, Key::Num3);
        type_text(h, q);
        let s = h.state().search.as_ref().unwrap();
        let v: Vec<_> = s.hits.iter().map(|x| x.name.clone()).collect();
        key(h, Modifiers::NONE, Key::Escape);
        v
    };
    let open = |h: &mut Harness<'static, App>, n: &str| {
        h.state_mut().open_file(&f.path(&format!("{dir}/{n}.kt")), None);
        steps(h, 2);
    };
    // equal scores: the newest first (Qa2 before Qa1), not the name order of the Files part
    assert_eq!(list(&mut h, "Qa"), ["Qa1.kt", "Qa2.kt"]);
    open(&mut h, "Qa1");
    open(&mut h, "Qa2");
    open(&mut h, "Zq19");
    assert_eq!(list(&mut h, "Qa"), ["Qa2.kt", "Qa1.kt"]);
    // Go to File keeps its name order
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    type_text(&mut h, "Qa");
    let v: Vec<_> = h.state().search.as_ref().unwrap().hits.iter().map(|x| x.name.clone()).collect();
    key(&mut h, Modifiers::NONE, Key::Escape);
    assert_eq!(v, ["Qa1.kt", "Qa2.kt"]);
    // an empty query lists the recent files, newest first
    assert_eq!(list(&mut h, "")[..2], ["Qa2.kt", "Qa1.kt"]);
    // a `/` in the query matches paths, and the recent files only by name: none on top
    assert_eq!(list(&mut h, "zq/Qa"), ["Qa1.kt", "Qa2.kt"]);
    assert_eq!(list(&mut h, "Qa:12/3"), ["Qa1.kt", "Qa2.kt"]);
    // one recent file on top (Zq19, once another file is in the editor), then the Files part's
    // 15 of the other 34 (not 16)
    open(&mut h, "Qa1");
    let v = list(&mut h, "Zq");
    assert_eq!((v.len(), v[0].as_str()), (16, "Zq19.kt"), "{v:?}");
    assert_eq!(v.iter().filter(|n| *n == "Zq19.kt").count(), 1);
    // 15 recent files at most, newest first; the Files part still gives its own 15 after them
    let zq: Vec<String> = (0..17).map(|i| format!("Zq{i:02}")).collect();
    for n in &zq {
        open(&mut h, n);
    }
    open(&mut h, "Qa1");
    let v = list(&mut h, "Zq");
    let newest: Vec<String> = zq.iter().rev().take(15).map(|n| format!("{n}.kt")).collect();
    assert_eq!(v[..15], newest[..], "{v:?}");
    assert_eq!(v.len(), 30, "{v:?}");
    // after them the Files part's 15 in its name order, with the 3 older recent files (not on top)
    let rest: Vec<String> = [0, 1].into_iter().chain(17..30).map(|i| format!("Zq{i:02}.kt")).collect();
    assert_eq!(v[15..], rest[..], "{v:?}");
    // a recent file deleted from the disk is not on top
    for n in ["Zq16", "Zq15", "Zq14"] {
        std::fs::remove_file(f.path(&format!("{dir}/{n}.kt"))).unwrap();
    }
    // Search before the watcher gets a turn, with the deleted files still in the project list.
    let a = h.state_mut();
    let stale: Vec<_> = (14..=16).map(|i| f.path(&format!("{dir}/Zq{i}.kt"))).collect();
    let files = &mut a.project.as_mut().unwrap().files;
    files.retain(|p| !stale.contains(p));
    files.extend(stale.iter().cloned());
    let hits = a.goto_hits(SearchKind::Everywhere, "Zq", &mut Wide::default());
    assert!(!hits.iter().any(|x| stale.contains(&x.path)));
    let v = list(&mut h, "Zq");
    // and still 15 on top: Zq13 down to Zq00, then the older Zq19 (where the Files part would
    // list another name)
    let newest: Vec<String> =
        (0..14).rev().chain([19]).map(|i| format!("Zq{i:02}.kt")).collect();
    assert_eq!(v[..15], newest[..], "{v:?}");
    // a jar without sources (it opens no tab) is not on top
    std::fs::write(f.path("Wq.jar"), "").unwrap();
    h.state_mut().open_file(&f.path("Wq.jar"), None);
    steps(&mut h, 2);
    assert!(!h.state().recent.contains(&f.path("Wq.jar")));
    assert_eq!(list(&mut h, "")[0], "Zq13.kt");
    // a file that cannot be read opens no tab and is not recent
    std::fs::write(f.path("Wb.kt"), [0xff, 0xfe]).unwrap();
    h.state_mut().open_file(&f.path("Wb.kt"), None);
    steps(&mut h, 2);
    assert!(!h.state().recent.contains(&f.path("Wb.kt")));
    // a library file is listed while its archive is there (also under a folder named `x!`); a
    // folder is not a file
    std::fs::create_dir_all(f.path("dm!")).unwrap();
    std::fs::write(f.path("dm!/Wn.jar"), "").unwrap();
    std::fs::create_dir_all(f.path("Zd.kt")).unwrap();
    let r = &mut h.state_mut().recent;
    r.insert(0, f.path("Wq.jar!/a/Qz.kt"));
    r.insert(0, f.path("gone.jar!/a/Qzz.kt"));
    r.insert(0, f.path("dm!/Wn.jar!/a/Qx.kt"));
    r.insert(0, f.path("Zd.kt"));
    assert_eq!(list(&mut h, "Qz"), ["Qz.kt"]);
    assert_eq!(list(&mut h, "Qx"), ["Qx.kt"]);
    assert!(list(&mut h, "Zd").is_empty());
    // a full history of 50: the 35 newest are gone, so the 15 on top come from its very end
    let r = &mut h.state_mut().recent;
    r.clear();
    r.extend((b'A'..=b'G').map(char::from).flat_map(|l| (0..5).map(move |i| format!("Zq{l}{i}"))).map(|n| f.path(&format!("{dir}/{n}.kt"))));
    r.extend((20..35).rev().map(|i| f.path(&format!("{dir}/Zq{i}.kt"))));
    assert_eq!(h.state().recent.len(), 50);
    let v = list(&mut h, "Zq");
    let oldest: Vec<String> = (20..35).rev().map(|i| format!("Zq{i}.kt")).collect();
    assert_eq!(v[..15], oldest[..], "{v:?}");
}

/// While a project opens (redesign B): "Opening <name>", the step under way above the thin 3 pt bar,
/// then the plain steps; no card.
#[test]
fn e2e_opening_view_shows_the_step_above_the_thin_bar_and_plain_steps() {
    let _f = Fixture::new("openingbar");
    let mut h = Harness::builder()
        .with_size([1280.0, 800.0])
        .build_eframe(|cc| App::new(cc, None));
    let (_tx, rx) = channel();
    h.state_mut().indexing = Some(rx);
    {
        let s = h.state_mut();
        let mut p = s.open_progress.lock().unwrap();
        p.name = "demo".into();
        p.step = 2;
        p.files = 4;
    }
    steps(&mut h, 4);
    let step = "Step 3 of 5: Reading the git branch";
    let bar = h
        .get_by_role_and_label(egui::accesskit::Role::ProgressIndicator, step)
        .rect();
    assert_eq!((bar.height(), bar.width()), (3.0, 640.0));
    let text = h
        .get_all_by_label(step)
        .map(|n| n.rect())
        .find(|r| *r != bar)
        .expect("the step text");
    assert!(text.bottom() <= bar.top(), "the step text is above the bar: {text:?} {bar:?}");
    let title = h.get_by_label("Opening demo").rect();
    assert!(title.bottom() <= text.top());
    for s in super::OPEN_STEPS {
        assert!(h.get_by_label(s).rect().top() > bar.bottom(), "{s} is listed under the bar");
    }
    assert!(h.get_by_label("4 files").rect().top() > bar.bottom());
}

// One owner for a waiting jump: a late answer opens only while the user has not moved on.

/// Shuts a test gate ([`super::hold`]) for the life of the value; a failed test opens it too.
struct Gate(&'static std::sync::atomic::AtomicBool);

impl Gate {
    fn shut(g: &'static std::sync::atomic::AtomicBool) -> Gate {
        g.store(true, std::sync::atomic::Ordering::SeqCst);
        Gate(g)
    }
    fn open(&self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.open();
    }
}

/// Runs frames for `ms` milliseconds, whatever happens (a late answer has time to land).
fn settle(h: &mut Harness<'static, App>, ms: u64) {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_millis(ms) {
        h.step();
        std::thread::sleep(Duration::from_millis(10));
    }
}

const C1_KT: &str = "package com.demo.loc\n\nimport demo.geo.Locator\n\nfun find(l: Locator, s: Locator.Spot) {\n    s.pin(2)\n    l.reset(true)\n}\n";

/// The library `demo.lib:geo` whose sources jar must be downloaded; Find.kt open and resolved,
/// the caret on `pin`.
fn c1_geo(name: &str) -> (Fixture, PathBuf, Harness<'static, App>) {
    let java = [("demo/geo/Locator.java", GEO_JAVA), ("demo/geo/Base.java", GEO_BASE)];
    let (f, file) = maven_fixture(name, &java, Some(&java), C1_KT).unwrap();
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 1);
    open(&mut h, &file);
    wait(&mut h, "resolved", |a| {
        let t = &a.tabs[a.active];
        a.xref.for_file(&t.path, t.rev).is_some()
    });
    place_cursor(&mut h, "pin(", 1);
    (f, file, h)
}

fn on_locator(a: &App) -> bool {
    a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/geo/Locator.java")
}

/// The fake kotlin-lsp answers Go to declaration a second late, always with the file's top.
fn c1_lsp(name: &str) -> (Fixture, Harness<'static, App>) {
    let f = Fixture::new(name);
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py");
    // SAFETY: tests run one at a time (SERIAL), so no other thread reads the environment now.
    unsafe {
        std::env::set_var("DROID_LITE_LSP", format!("python3 {}", script.display()));
        std::env::set_var("FAKE_LSP_DEF_DELAY", "1");
    }
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    wait(&mut h, "lsp ready", |a| a.lsp.as_ref().is_some_and(|l| l.ready));
    // SAFETY: as above; the server has started with them
    unsafe {
        std::env::remove_var("DROID_LITE_LSP");
        std::env::remove_var("FAKE_LSP_DEF_DELAY");
    }
    place_cursor(&mut h, "UserCard(User(", 1);
    key(&mut h, Modifiers::NONE, Key::F3);
    assert!(tab(&h).text[tab(&h).cursor..].starts_with("UserCard(user: User"), "the project's answer");
    (f, h)
}

#[test]
fn e2e_c1_a_late_kotlin_lsp_answer_is_dropped_after_the_user_moves_the_caret() {
    let (_f, mut h) = c1_lsp("c1lspcaret");
    key(&mut h, Modifiers::NONE, Key::ArrowDown);
    let at = tab(&h).cursor;
    settle(&mut h, 2500);
    assert_eq!(tab(&h).cursor, at, "kotlin-lsp's late answer moved the caret");
}

#[test]
fn e2e_c1_a_late_kotlin_lsp_answer_is_dropped_under_an_open_dialog() {
    let (_f, mut h) = c1_lsp("c1lspdialog");
    let at = tab(&h).cursor;
    key(&mut h, Modifiers::COMMAND, Key::L);
    assert!(h.state().search.is_some(), "Go to line is open");
    settle(&mut h, 2500);
    assert!(h.state().search.is_some(), "Go to line is still open");
    assert_eq!(tab(&h).cursor, at, "kotlin-lsp's late answer moved the caret under the dialog");
}

#[test]
fn e2e_c1_a_resolver_waiting_jump_is_dropped_by_a_dialog_at_the_same_caret() {
    let (_f, file, mut h) = c1_geo("c1resolvedialog");
    let gate = Gate::shut(&super::hold::RESOLVE);
    // a new revision: the file pass has not run, so the jump waits for the worker's answer
    let a = h.state_mut();
    a.tabs[a.active].rev = new_rev();
    a.goto_definition();
    assert!(a.goto_pending.is_some());
    key(&mut h, Modifiers::COMMAND, Key::L);
    assert!(h.state().search.is_some(), "Go to line is open");
    gate.open();
    settle(&mut h, 2500);
    assert_eq!(tab(&h).path, file, "the old jump opened under the dialog: {}", h.state().status);
    assert!(h.state().search.is_some(), "Go to line is still open");
}

#[test]
fn e2e_c1_a_slow_library_lookup_is_dropped_after_the_user_moves_the_caret() {
    let (_f, file, mut h) = c1_geo("c1lookcaret");
    let gate = Gate::shut(&super::hold::LOOKUP);
    key(&mut h, Modifiers::NONE, Key::F3);
    assert!(h.state().lib_reading());
    key(&mut h, Modifiers::NONE, Key::ArrowRight);
    let at = tab(&h).cursor;
    gate.open();
    settle(&mut h, 2500);
    assert_eq!(tab(&h).path, file, "the old jump opened after the caret moved: {}", h.state().status);
    assert_eq!(tab(&h).cursor, at);
}

#[test]
fn e2e_c1_a_slow_library_lookup_is_dropped_under_an_open_dialog() {
    let (_f, file, mut h) = c1_geo("c1lookdialog");
    let gate = Gate::shut(&super::hold::LOOKUP);
    key(&mut h, Modifiers::NONE, Key::F3);
    assert!(h.state().lib_reading());
    key(&mut h, Modifiers::COMMAND, Key::L);
    assert!(h.state().search.is_some(), "Go to line is open");
    gate.open();
    settle(&mut h, 2500);
    assert_eq!(tab(&h).path, file, "the old jump opened under the dialog: {}", h.state().status);
    assert!(h.state().search.is_some(), "Go to line is still open");
}

#[test]
fn e2e_c1_a_dropped_download_finishes_and_writes_no_message_over_a_newer_one() {
    let (f, file, mut h) = c1_geo("c1fetchmsg");
    let gate = Gate::shut(&super::hold::FETCH);
    key(&mut h, Modifiers::NONE, Key::F3);
    wait(&mut h, "downloading", |a| a.status.starts_with("Downloading demo.lib:geo:1.0 sources"));
    key(&mut h, Modifiers::NONE, Key::ArrowRight);
    h.state_mut().status = "a newer message".into();
    gate.open();
    wait(&mut h, "the download ended", |a| !a.fetches.ended.is_empty());
    settle(&mut h, 1000);
    assert_eq!(h.state().status, "a newer message");
    assert_eq!(tab(&h).path, file, "the dropped jump opened");
    assert!(f.config.join("sources/demo.lib/geo/1.0/geo-1.0-sources.jar").is_file(), "it is cached");
    assert_eq!(h.state().fetches.started, 1);
}

#[test]
fn e2e_c1_a_slow_jump_still_opens_when_the_user_waits() {
    let (_f, file, mut h) = c1_geo("c1waits");
    // a slow download
    let gate = Gate::shut(&super::hold::FETCH);
    key(&mut h, Modifiers::NONE, Key::F3);
    wait(&mut h, "downloading", |a| a.status.starts_with("Downloading demo.lib:geo:1.0 sources"));
    settle(&mut h, 300);
    gate.open();
    wait(&mut h, "Locator.java after the download", on_locator);
    // a slow lookup (the jar is cached now)
    open(&mut h, &file);
    place_cursor(&mut h, "pin(", 1);
    let gate = Gate::shut(&super::hold::LOOKUP);
    key(&mut h, Modifiers::NONE, Key::F3);
    assert!(h.state().lib_reading());
    settle(&mut h, 300);
    gate.open();
    wait(&mut h, "Locator.java after the lookup", on_locator);
    // a slow resolver answer
    open(&mut h, &file);
    place_cursor(&mut h, "pin(", 1);
    let gate = Gate::shut(&super::hold::RESOLVE);
    let a = h.state_mut();
    a.tabs[a.active].rev = new_rev();
    a.goto_definition();
    assert!(a.goto_pending.is_some());
    settle(&mut h, 300);
    gate.open();
    wait(&mut h, "Locator.java after the resolver", on_locator);
    drop(gate);
    assert_eq!(h.state().fetches.started, 1);
}

#[test]
fn e2e_c1_a_slow_library_lookup_is_dropped_when_settings_open_by_a_click() {
    let (_f, file, mut h) = c1_geo("c1looksettings");
    let gate = Gate::shut(&super::hold::LOOKUP);
    key(&mut h, Modifiers::NONE, Key::F3);
    assert!(h.state().lib_reading());
    // as the rail's Settings button does (not a command)
    h.state_mut().show_settings = true;
    steps(&mut h, 3);
    gate.open();
    settle(&mut h, 2500);
    assert_eq!(tab(&h).path, file, "the old jump opened behind Settings: {}", h.state().status);
}

#[test]
fn e2e_c1_a_late_kotlin_lsp_answer_still_opens_when_the_user_waits_even_beside_its_own_picker() {
    let (f, mut h) = c1_lsp("c1lspwaits");
    // the user does nothing: kotlin-lsp's answer (the file's top) opens, as before
    wait(&mut h, "kotlin-lsp's answer", |a| a.tabs[a.active].cursor == 0);
    // several project declarations: the jump's own picker opens; kotlin-lsp may still answer
    place_cursor(&mut h, "UserCard(User(", 1);
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    let hit = |needle: &str| {
        let offset = tab(&h).text.find(needle).unwrap() + 4;
        Hit { name: needle[4..].into(), detail: String::new(), path: card.clone(), offset, score: 0 }
    };
    let defs = vec![hit("fun UserCard("), hit("fun UserCardPreview(")];
    let at = tab(&h).cursor;
    h.state_mut().goto_defs("UserCard".into(), card.clone(), at, defs);
    steps(&mut h, 3);
    assert!(h.state().search.is_some(), "the picker is open");
    assert_eq!(tab(&h).cursor, at);
    wait(&mut h, "kotlin-lsp's answer beside the picker", |a| a.tabs[a.active].cursor == 0);
}

type Step = fn(&mut Harness<'static, App>);

/// Each user action that raises the number outside a command, done while a library lookup
/// waits: the late answer must not open. A row calls the action's handler (as its click or key
/// does); a click on a sticky line is not driven here.
#[test]
fn e2e_c1_each_user_action_drops_a_waiting_jump() {
    let (_f, file, mut h) = c1_geo("c1table");
    let none: Step = |_| {};
    let rows: [(&str, Step, Step); 10] = [
        ("a gutter usage count with several targets", none, |h| {
            let file = tab(h).path.clone();
            let hit = |offset| Hit { name: "find".into(), detail: String::new(), path: file.clone(), offset, score: 0 };
            let ctx = h.ctx.clone();
            h.state_mut().handle(super::gutter::Request::Pick("Usages of find".into(), vec![hit(0), hit(10)]), &ctx);
        }),
        ("revert a change bar", none, |h| {
            let hunk = crate::git::Hunk { new_start: 0, new_len: 1, old: vec!["package com.demo.loc".into()] };
            h.state_mut().revert_hunk(&hunk);
        }),
        ("Diff: toggle", none, |h| h.state_mut().diff_ctl(super::diff_view::Ctl::Toggle)),
        ("Diff: next change", none, |h| h.state_mut().diff_ctl(super::diff_view::Ctl::Jump(true))),
        ("Find bar: next button", |h| h.state_mut().open_find(), |h| h.get_by_label("↓").click()),
        ("accept a completion", none, |h| h.state_mut().accept_completion()),
        ("apply a quick fix", none, |h| h.state_mut().apply_fix(crate::android_kit::Fix::default())),
        ("expand a template", none, |h| {
            let t = crate::android_kit::Template { abbr: "x", about: "", body: "", imports: &[] };
            let at = tab(h).cursor;
            h.state_mut().expand_template(at, at, &t);
        }),
        ("Extract variable: apply", none, |h| {
            let (path, at) = (tab(h).path.clone(), tab(h).text.find("pin(2)").unwrap() + 4);
            h.state_mut().apply_extract(&path, &(at..at + 1), "level");
        }),
        ("a window replaced by a click", |h| h.state_mut().search = Some(Search::new(SearchKind::GotoLine)), |h| {
            h.state_mut().search = Some(Search::new(SearchKind::Everywhere))
        }),
    ];
    let mut opened = Vec::new();
    for (name, before, act) in rows {
        open(&mut h, &file);
        let a = h.state_mut();
        (a.search, a.find, a.refactor) = (None, None, None);
        steps(&mut h, 3);
        before(&mut h);
        steps(&mut h, 3);
        place_cursor(&mut h, "pin(", 1);
        let gate = Gate::shut(&super::hold::LOOKUP);
        h.state_mut().goto_definition();
        assert!(h.state().lib_reading(), "{name}: the jump waits");
        act(&mut h);
        steps(&mut h, 3);
        gate.open();
        settle(&mut h, 2000);
        if tab(&h).path != file {
            opened.push(name);
        }
    }
    assert!(opened.is_empty(), "the late answer opened after: {opened:?}");
}

#[test]
fn e2e_c1_a_gutter_picker_over_the_jumps_own_picker_drops_kotlin_lsps_late_answer() {
    let (f, mut h) = c1_lsp("c1lspgutter");
    wait(&mut h, "the first answer", |a| a.tabs[a.active].cursor == 0);
    place_cursor(&mut h, "UserCard(User(", 1);
    let card = f.path("app/src/main/java/com/demo/ui/UserCard.kt");
    let hit = |offset| Hit { name: "UserCard".into(), detail: String::new(), path: card.clone(), offset, score: 0 };
    let at = tab(&h).cursor;
    // the jump's own picker; kotlin-lsp's answer still waits
    h.state_mut().goto_defs("UserCard".into(), card.clone(), at, vec![hit(10), hit(20)]);
    steps(&mut h, 3);
    assert!(h.state().search.is_some(), "the jump's own picker");
    // the user clicks a gutter usage count with several targets: a picker over the picker
    let ctx = h.ctx.clone();
    h.state_mut().handle(super::gutter::Request::Pick("Usages of UserCard".into(), vec![hit(10), hit(20)]), &ctx);
    steps(&mut h, 3);
    settle(&mut h, 2500);
    assert_eq!(tab(&h).cursor, at, "kotlin-lsp's late answer opened over the user's picker");
}

/// Each way a library source opens in a new tab, from a jar: its archive read runs on a worker,
/// never on the editor's thread (a big jar stalls the frame). All rows are run, then reported.
#[test]
fn e2e_c2_a_library_source_from_a_jar_is_read_off_the_ui_thread() {
    let f = Fixture::new("c2reads");
    let home = f.config.join("gradle-home");
    if !crate::libs::tests::fake_cache(&home) {
        eprintln!("no javac: skipped");
        return;
    }
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_GRADLE_HOME", &home) };
    std::fs::create_dir_all(f.path("gradle")).unwrap();
    std::fs::write(
        f.path("gradle/libs.versions.toml"),
        "[libraries]\ndemo-ui = { module = \"demo.lib:ui\", version = \"1.0\" }\n",
    )
    .unwrap();
    let use_kt = f.path("app/src/main/java/com/demo/ui/Use.kt");
    std::fs::write(&use_kt, "package com.demo.ui\n\nfun show(repo: Repo, card: Card) {\n    CoreButton()\n}\n").unwrap();
    let load_kt = f.path("app/src/main/java/com/demo/ui/Load.kt");
    std::fs::write(&load_kt, "package com.demo.ui\n\nimport demo.core.Repo\n\nfun use(repo: Repo) {\n    repo.load()\n}\n").unwrap();
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 2);
    // no library tab open, so each row opens a new one (an open tab is not read again)
    let fresh = |h: &mut Harness<'static, App>, file: &Path| {
        h.state_mut().tabs.retain(|t| !crate::libs::is_archive_path(&t.path));
        h.state_mut().active = 0;
        open(h, file);
        crate::libs::READS.with(|r| r.set(0));
    };
    let on = |a: &App, end: &str| a.tabs[a.active].path.to_string_lossy().ends_with(end);
    let mut bad = Vec::new();
    let mut check = |h: &mut Harness<'static, App>, row: &str, end: &str| {
        wait(h, row, |a| on(a, end));
        let n = crate::libs::READS.with(|r| r.get());
        if n != 0 {
            bad.push(format!("{row}: {n} archive read(s) on the UI thread"));
        }
    };
    // a library member the lookup worker finds once (one result opens)
    fresh(&mut h, &load_kt);
    goto_at(&mut h, &load_kt, "repo.load()", 6);
    check(&mut h, "one lookup result", "!/demo/core/Repo.kt");
    // a library class with one indexed hit (F3 on the type)
    fresh(&mut h, &use_kt);
    place_cursor(&mut h, "repo: Repo", 6);
    key(&mut h, Modifiers::NONE, Key::F3);
    check(&mut h, "one library class hit", "!/demo/core/Repo.kt");
    // the picker of two libraries: the item with sources
    fresh(&mut h, &use_kt);
    place_cursor(&mut h, "card: Card", 7);
    key(&mut h, Modifiers::NONE, Key::F3);
    let s = h.state_mut().search.as_mut().expect("the libraries picker");
    s.selected = s.hits.iter().position(|x| x.path.to_string_lossy().ends_with("Card.kt")).expect("Card.kt listed");
    key(&mut h, Modifiers::NONE, Key::Enter);
    check(&mut h, "picker choice", "!/demo/zed/Card.kt");
    // Go to class, second press (library items): a chosen library class
    fresh(&mut h, &use_kt);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "Repo");
    let s = h.state_mut().search.as_mut().unwrap();
    s.selected = s.hits.iter().position(|x| x.name == "Repo").expect("Repo listed");
    key(&mut h, Modifiers::NONE, Key::Enter);
    check(&mut h, "Go to class choice", "!/demo/core/Repo.kt");
    let t = tab(&h);
    assert_eq!(t.cursor, t.text.find("interface Repo").unwrap() + "interface ".len(), "at the declaration");
    // `Repo:2:3`: at that line and column, not at the declaration
    fresh(&mut h, &use_kt);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    key(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::T);
    type_text(&mut h, "Repo:2:3");
    let s = h.state_mut().search.as_mut().unwrap();
    s.selected = s.hits.iter().position(|x| x.name == "Repo").expect("Repo listed");
    key(&mut h, Modifiers::NONE, Key::Enter);
    check(&mut h, "Go to class choice with a line", "!/demo/core/Repo.kt");
    steps(&mut h, 2);
    let t = tab(&h);
    assert_eq!(t.cursor, t.text.find("interface Repo").unwrap() + 2, "at line 2, column 3");
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The picker's choice read on a worker still opens when the user does nothing meanwhile, at the
/// declaration; a dialog the user opens first drops it.
#[test]
fn e2e_c2_a_chosen_library_item_opens_after_its_read_unless_the_user_moved_on() {
    let f = Fixture::new("c2pick");
    let home = f.config.join("gradle-home");
    if !crate::libs::tests::fake_cache(&home) {
        eprintln!("no javac: skipped");
        return;
    }
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe { std::env::set_var("DROID_LITE_GRADLE_HOME", &home) };
    std::fs::create_dir_all(f.path("gradle")).unwrap();
    std::fs::write(
        f.path("gradle/libs.versions.toml"),
        "[libraries]\ndemo-ui = { module = \"demo.lib:ui\", version = \"1.0\" }\n",
    )
    .unwrap();
    let use_kt = f.path("app/src/main/java/com/demo/ui/Use.kt");
    std::fs::write(&use_kt, "package com.demo.ui\n\nfun show(card: Card) {\n}\n").unwrap();
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 2);
    let choose = |h: &mut Harness<'static, App>| {
        open(h, &use_kt);
        place_cursor(h, "card: Card", 7);
        key(h, Modifiers::NONE, Key::F3);
        let s = h.state_mut().search.as_mut().expect("the libraries picker");
        s.selected = s.hits.iter().position(|x| x.path.to_string_lossy().ends_with("Card.kt")).expect("Card.kt listed");
        key(h, Modifiers::NONE, Key::Enter);
    };
    // the user opens Go to line while the read waits: it is dropped
    let gate = Gate::shut(&super::hold::LOOKUP);
    choose(&mut h);
    key(&mut h, Modifiers::COMMAND, Key::L);
    assert!(h.state().search.is_some(), "Go to line is open");
    gate.open();
    settle(&mut h, 1500);
    assert_eq!(tab(&h).path, use_kt, "the read opened under the dialog: {}", h.state().status);
    assert!(h.state().search.is_some(), "Go to line is still open");
    key(&mut h, Modifiers::NONE, Key::Escape);
    // the user waits: it opens, at `class Card`
    let gate = Gate::shut(&super::hold::LOOKUP);
    choose(&mut h);
    settle(&mut h, 300);
    gate.open();
    wait(&mut h, "Card.kt", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/zed/Card.kt"));
    steps(&mut h, 2);
    let t = tab(&h);
    assert_eq!(t.cursor, t.text.find("class Card").unwrap() + "class ".len());
}

/// A file reloaded from disk while its jump waits for the resolver: the jump is dropped, not asked
/// again for whatever word is at the caret now.
#[test]
fn e2e_c2_a_resolver_waiting_jump_is_dropped_by_an_outside_reload() {
    let (_f, file, mut h) = c1_geo("c2reload");
    let gate = Gate::shut(&super::hold::RESOLVE);
    let a = h.state_mut();
    a.tabs[a.active].rev = new_rev();
    a.goto_definition();
    assert!(a.goto_pending.is_some());
    // the same offsets now hold `reset`, another library call
    let text = C1_KT.replace("    s.pin(2)\n    l.reset(true)", "    l.reset(true)\n    s.pin(2)");
    let ctx = h.ctx.clone();
    h.state_mut().apply_disk_changes(vec![super::disk::DiskChange::File(file.clone(), text, None)], &ctx);
    assert!(tab(&h).text.starts_with(&C1_KT[..C1_KT.find("    s.pin").unwrap()]) && tab(&h).text.contains("l.reset(true)\n    s.pin"), "reloaded");
    gate.open();
    settle(&mut h, 3000);
    assert_eq!(tab(&h).path, file, "the jump opened after the reload: {}", h.state().status);
    assert!(!h.state().lib_reading());
}

/// kotlin-lsp beside the reads on a worker. F3 on a library class with one hit: the read lands
/// and kotlin-lsp's later answer still opens, as when the open was direct. A picker choice is the
/// user's: kotlin-lsp's answer that comes while the read waits is dropped, and the choice opens.
#[test]
fn e2e_c2_kotlin_lsp_answers_beside_a_library_read() {
    let f = Fixture::new("c2lsp");
    let home = f.config.join("gradle-home");
    if !crate::libs::tests::fake_cache(&home) {
        eprintln!("no javac: skipped");
        return;
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py");
    // SAFETY: the fixture holds the SERIAL lock.
    unsafe {
        std::env::set_var("DROID_LITE_GRADLE_HOME", &home);
        std::env::set_var("DROID_LITE_LSP", format!("python3 {}", script.display()));
        std::env::set_var("FAKE_LSP_DEF_DELAY", "1");
    }
    std::fs::create_dir_all(f.path("gradle")).unwrap();
    std::fs::write(
        f.path("gradle/libs.versions.toml"),
        "[libraries]\ndemo-ui = { module = \"demo.lib:ui\", version = \"1.0\" }\n",
    )
    .unwrap();
    let use_kt = f.path("app/src/main/java/com/demo/ui/Use.kt");
    std::fs::write(&use_kt, "package com.demo.ui\n\nfun show(repo: Repo, card: Card) {\n}\n").unwrap();
    let mut h = f.harness();
    wait(&mut h, "libraries", |a| a.libs.artifacts == 2);
    open(&mut h, &use_kt);
    wait(&mut h, "lsp ready", |a| a.lsp.as_ref().is_some_and(|l| l.ready));
    // SAFETY: as above; the server has started with them
    unsafe {
        std::env::remove_var("DROID_LITE_LSP");
        std::env::remove_var("FAKE_LSP_DEF_DELAY");
    }
    // one library class hit: Repo.kt opens, then kotlin-lsp's answer (the file's top)
    place_cursor(&mut h, "repo: Repo", 6);
    key(&mut h, Modifiers::NONE, Key::F3);
    wait(&mut h, "Repo.kt", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/core/Repo.kt"));
    wait(&mut h, "kotlin-lsp's answer after the read", |a| a.tabs[a.active].path == use_kt && a.tabs[a.active].cursor == 0);
    // the picker's choice waits for its read past kotlin-lsp's answer: the choice opens
    place_cursor(&mut h, "card: Card", 7);
    key(&mut h, Modifiers::NONE, Key::F3);
    let s = h.state_mut().search.as_mut().expect("the libraries picker");
    s.selected = s.hits.iter().position(|x| x.path.to_string_lossy().ends_with("Card.kt")).expect("Card.kt listed");
    let gate = Gate::shut(&super::hold::LOOKUP);
    key(&mut h, Modifiers::NONE, Key::Enter);
    settle(&mut h, 2000);
    assert_eq!(tab(&h).path, use_kt, "nothing opened yet");
    assert_ne!(tab(&h).cursor, 0, "kotlin-lsp's answer moved the caret after the choice");
    gate.open();
    wait(&mut h, "Card.kt", |a| a.tabs[a.active].path.to_string_lossy().ends_with("!/demo/zed/Card.kt"));
}

/// Code room (redesign PR 3a): only the editor at start; Files, Preview and Structure in its head.
#[test]
fn e2e_code_room_panels_open_on_demand() {
    let f = Fixture::new("code-room");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    steps(&mut h, 2);
    let a = h.state();
    assert!(!a.show_project && !a.show_right && !a.show_bottom, "only the editor at start");
    // Files opens the tree beside the editor, a second click closes it
    let files = format!("{}  Files", ic::FOLDER_SIMPLE);
    h.get_by_label(&files).click();
    steps(&mut h, 2);
    assert!(h.state().show_project && !h.state().prs.shown);
    assert!(h.query_all_by_label(&format!("{}  Project", ic::TREE_STRUCTURE)).next().is_some());
    h.get_by_label(&files).click();
    steps(&mut h, 2);
    assert!(!h.state().show_project);
    // Files on the pull request list shows the tree, it does not close the drawer
    h.state_mut().show_project = true;
    h.state_mut().prs.shown = true;
    steps(&mut h, 2);
    h.get_by_label(&files).click();
    steps(&mut h, 2);
    assert!(h.state().show_project && !h.state().prs.shown);
    h.get_by_label(&files).click();
    steps(&mut h, 2);
    // Preview opens the right pane on its Compose tab, a second click closes it
    h.get_by_label("Preview").click();
    steps(&mut h, 2);
    assert!(h.state().show_right && h.state().right == Right::Compose);
    // on Current changes, Preview switches the tab and keeps the pane
    h.state_mut().right = Right::Changes;
    steps(&mut h, 2);
    h.get_by_label("Preview").click();
    steps(&mut h, 2);
    assert!(h.state().show_right && h.state().right == Right::Compose);
    h.get_by_label("Preview").click();
    steps(&mut h, 2);
    assert!(!h.state().show_right);
    // Structure opens the same file outline as the Structure shortcut
    h.get_by_label("Structure").click();
    steps(&mut h, 2);
    assert_eq!(h.state().search.as_ref().map(|s| s.kind), Some(SearchKind::Structure));
}

/// Esc closes the newest pane, only when nothing else takes it; the edit, caret and undo stay and
/// typing goes on in the editor.
#[test]
fn e2e_code_room_esc_closes_newest_pane_and_keeps_the_edit() {
    let f = Fixture::new("code-esc");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    place_cursor(&mut h, "fun UserCard", 0);
    let before = tab(&h).text.clone();
    type_text(&mut h, "x");
    assert!(tab(&h).dirty());
    let edited = tab(&h).text.clone();
    let caret = tab(&h).cursor;
    let ctx = h.ctx.clone();
    h.state_mut().run(Action::ToggleProject, &ctx);
    steps(&mut h, 2);
    h.state_mut().run(Action::ToggleRight, &ctx);
    steps(&mut h, 2);
    assert!(h.state().show_project && h.state().show_right);
    key(&mut h, Modifiers::NONE, Key::Escape);
    assert!(h.state().show_project && !h.state().show_right, "the newest pane first");
    key(&mut h, Modifiers::NONE, Key::Escape);
    assert!(!h.state().show_project);
    assert_eq!(tab(&h).text, edited);
    assert_eq!(tab(&h).cursor, caret);
    assert!(tab(&h).dirty());
    // the editor has the focus again: typing goes on at the caret, and undo still has the edit
    type_text(&mut h, "y");
    assert!(tab(&h).text.contains("xyfun UserCard"), "typing after Esc goes to the editor");
    let with_y = tab(&h).text.clone();
    key(&mut h, Modifiers::COMMAND, Key::Z);
    assert_ne!(tab(&h).text, with_y, "undo works after Esc");
    // the edit made before Esc is still in the undo history: undo reaches the text before it
    for _ in 0..3 {
        if tab(&h).text != before {
            key(&mut h, Modifiers::COMMAND, Key::Z);
        }
    }
    assert_eq!(tab(&h).text, before, "undo history from before Esc is kept");

    // an open search window takes Esc: the drawer stays
    h.state_mut().run(Action::ToggleProject, &ctx);
    steps(&mut h, 2);
    h.state_mut().search = Some(Search::new(SearchKind::Class));
    steps(&mut h, 2);
    key(&mut h, Modifiers::NONE, Key::Escape);
    assert!(h.state().search.is_none() && h.state().show_project);
    // a waiting Go to declaration takes Esc too (it drops the late answer): the drawer stays
    let (_tx, rx) = std::sync::mpsc::channel();
    let path = tab(&h).path.clone();
    let nav = h.state().nav;
    h.state_mut().goto_pending = Some((nav, path, 0, 0, false, rx));
    key(&mut h, Modifiers::NONE, Key::Escape);
    assert!(h.state().show_project, "Esc dropped the waiting jump only");
    key(&mut h, Modifiers::NONE, Key::Escape);
    assert!(!h.state().show_project);
    // the Review room's pull request list is a room, not a drawer: Esc keeps it
    h.get_by_label("Review").click();
    steps(&mut h, 2);
    key(&mut h, Modifiers::NONE, Key::Escape);
    assert!(h.state().show_project && h.state().prs.shown);

    // the other order: Preview first, then Files: Esc closes Files first
    h.get_by_label("Code").click();
    steps(&mut h, 2);
    assert!(!h.state().show_project && !h.state().show_right);
    h.state_mut().run(Action::ToggleRight, &ctx);
    steps(&mut h, 2);
    h.state_mut().run(Action::ToggleProject, &ctx);
    steps(&mut h, 2);
    key(&mut h, Modifiers::NONE, Key::Escape);
    assert!(!h.state().show_project && h.state().show_right, "Files was opened last");
    // Esc in the Files filter only leaves the filter: both panes stay
    h.state_mut().run(Action::ToggleProject, &ctx);
    steps(&mut h, 2);
    let input = h
        .get_all_by_role(egui::accesskit::Role::TextInput)
        .map(|n| n.rect())
        .min_by(|a, b| a.left().total_cmp(&b.left()))
        .expect("filter field");
    click_at(&mut h, input.center(), egui::PointerButton::Primary);
    steps(&mut h, 2);
    key(&mut h, Modifiers::NONE, Key::Escape);
    assert!(h.state().show_project && h.state().show_right, "Esc left the filter only");
    key(&mut h, Modifiers::NONE, Key::Escape);
    assert!(!h.state().show_project && h.state().show_right);
}

/// Completion open in the last tab, then the tab closes: Esc still closes a pane afterwards.
#[test]
fn e2e_code_room_esc_after_the_last_tab_closed_with_completion_open() {
    let f = Fixture::new("code-esc-empty");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    place_cursor(&mut h, "user: User", "user: Use".len());
    // `Use` has an index entry (User); `mo` in `Column(mo` had none in this fixture: no list
    key(&mut h, Modifiers::CTRL, Key::Space);
    wait(&mut h, "completion", |a| a.completion.is_some());
    key(&mut h, Modifiers::COMMAND, Key::W);
    assert!(h.state().tabs.is_empty());
    let ctx = h.ctx.clone();
    h.state_mut().run(Action::ToggleProject, &ctx);
    steps(&mut h, 2);
    assert!(h.state().show_project);
    key(&mut h, Modifiers::NONE, Key::Escape);
    assert!(!h.state().show_project, "a closed tab's completion does not keep Esc");
}

/// Review opens the drawer with the pull requests; back in Code the drawer is as the user had it.
#[test]
fn e2e_code_room_review_gives_the_drawer_back() {
    let f = Fixture::new("code-review");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    steps(&mut h, 2);
    assert!(!h.state().show_project);
    h.get_by_label("Review").click();
    steps(&mut h, 2);
    assert!(h.state().show_project && h.state().prs.shown);
    h.get_by_label("Code").click();
    steps(&mut h, 2);
    assert!(!h.state().show_project && !h.state().prs.shown, "closed before Review, closed after");
    let ctx = h.ctx.clone();
    h.state_mut().run(Action::ToggleProject, &ctx);
    steps(&mut h, 2);
    h.get_by_label("Review").click();
    steps(&mut h, 2);
    h.get_by_label("Code").click();
    steps(&mut h, 2);
    assert!(h.state().show_project && !h.state().prs.shown, "open before Review, open after");
    h.state_mut().run(Action::ToggleProject, &ctx);
    steps(&mut h, 2);
    assert!(!h.state().show_project);
    // a click on the pull request tab that is already picked is no choice: Code gives it back
    h.get_by_label("Review").click();
    steps(&mut h, 2);
    h.get_by_label(&format!("{}  Pull requests", ic::GIT_PULL_REQUEST)).click();
    steps(&mut h, 2);
    h.get_by_label("Code").click();
    steps(&mut h, 2);
    assert!(!h.state().show_project, "a click on the picked tab changed nothing");
    // Review, another room, then Code: still the drawer from before Review
    h.get_by_label("Review").click();
    steps(&mut h, 2);
    h.get_by_label("Build").click();
    steps(&mut h, 2);
    h.get_by_label("Code").click();
    steps(&mut h, 2);
    assert!(!h.state().show_project);
    // Files (⌘1) after focus mode from Review shows the tree, not the pull requests
    h.get_by_label("Review").click();
    steps(&mut h, 2);
    h.state_mut().focus = true;
    steps(&mut h, 2);
    key(&mut h, Modifiers::COMMAND, Key::Num1);
    assert!(!h.state().focus && h.state().show_project && !h.state().prs.shown);
    // Review dragged closed, then ⌘1: the tree too
    h.get_by_label("Review").click();
    steps(&mut h, 2);
    h.state_mut().show_project = false;
    steps(&mut h, 2);
    key(&mut h, Modifiers::COMMAND, Key::Num1);
    assert!(h.state().show_project && !h.state().prs.shown);
}

/// Review's saved drawer ends when the drawer closes another way than ⌘1: Code then leaves it
/// closed (a drag, or focus mode and another panel's key).
#[test]
fn e2e_code_room_a_drawer_closed_in_review_stays_closed_in_code() {
    let f = Fixture::new("code-review-close");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    let ctx = h.ctx.clone();
    h.state_mut().run(Action::ToggleProject, &ctx);
    steps(&mut h, 2);
    assert!(h.state().show_project);
    // dragged closed: the panel writes `show_project = false`
    h.get_by_label("Review").click();
    steps(&mut h, 2);
    h.state_mut().show_project = false;
    steps(&mut h, 2);
    h.get_by_label("Review").click();
    steps(&mut h, 2);
    h.get_by_label("Code").click();
    steps(&mut h, 2);
    assert!(!h.state().show_project, "closed in Review by a drag, closed in Code");
    // focus mode, then ⌘9 leaves it with only the right pane
    h.state_mut().run(Action::ToggleProject, &ctx);
    steps(&mut h, 2);
    h.get_by_label("Review").click();
    steps(&mut h, 2);
    h.state_mut().focus = true;
    steps(&mut h, 2);
    key(&mut h, Modifiers::COMMAND, Key::Num9);
    assert!(!h.state().focus && !h.state().show_project && h.state().show_right);
    h.get_by_label("Code").click();
    steps(&mut h, 2);
    assert!(!h.state().show_project, "closed by focus mode and ⌘9, closed in Code");
}

/// The status line lost its three panel buttons; each of their jobs has a mouse and a key way.
#[test]
fn e2e_code_room_status_bar_jobs_by_mouse_and_key() {
    let f = Fixture::new("code-status");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    steps(&mut h, 2);
    for gone in [ic::TREE_STRUCTURE, ic::TERMINAL, ic::CUBE] {
        assert!(h.query_by_label(gone).is_none(), "status bar button {gone} is still there");
    }
    assert!(Action::ToggleProject.label().contains("Files"));
    assert!(Action::ToggleRight.label().contains("Preview"));
    // the problem count opens the Problems list
    wait(&mut h, "a problem", |a| a.problem_count() > 0);
    steps(&mut h, 2);
    let n = h.state().problem_count();
    let label = format!("{}  {n} problem{}", ic::WARNING, if n == 1 { "" } else { "s" });
    h.get_by_label(&label).click();
    steps(&mut h, 2);
    assert!(h.state().show_bottom && h.state().bottom == Bottom::Problems);
    // the bottom panel by key, and closed by mouse with the Code room
    key(&mut h, Modifiers::COMMAND, Key::Num4);
    assert!(!h.state().show_bottom);
    key(&mut h, Modifiers::COMMAND, Key::Num4);
    assert!(h.state().show_bottom);
    h.get_by_label("Code").click();
    steps(&mut h, 2);
    assert!(!h.state().show_bottom);
    // Files and Preview by key
    key(&mut h, Modifiers::COMMAND, Key::Num1);
    assert!(h.state().show_project);
    key(&mut h, Modifiers::COMMAND, Key::Num9);
    assert!(h.state().show_right && h.state().right == Right::Compose);
    // Locate file opens the drawer on the tree
    key(&mut h, Modifiers::COMMAND, Key::Num1);
    assert!(!h.state().show_project);
    let ctx = h.ctx.clone();
    h.state_mut().run(Action::LocateFile, &ctx);
    steps(&mut h, 2);
    assert!(h.state().show_project && !h.state().prs.shown);
}

/// With no problems there is no count button: the bottom panel comes back by mouse from a room,
/// on that room's tab, after ⌘4 or the Code room closed it.
#[test]
fn e2e_code_room_bottom_panel_back_by_mouse_with_no_problems() {
    let f = Fixture::new("code-no-problems");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/data/User.kt"));
    steps(&mut h, 10);
    assert_eq!(h.state().problem_count(), 0);
    assert!(h.query_by_label(&format!("{}  0 problems", ic::WARNING)).is_none());
    h.get_by_label("Build").click();
    steps(&mut h, 2);
    assert!(h.state().show_bottom && h.state().bottom == Bottom::Build);
    key(&mut h, Modifiers::COMMAND, Key::Num4);
    assert!(!h.state().show_bottom);
    h.get_by_label("Build").click();
    steps(&mut h, 2);
    assert!(h.state().show_bottom && h.state().bottom == Bottom::Build, "back by mouse after ⌘4");
    h.get_by_label("Speed").click();
    steps(&mut h, 2);
    assert!(h.state().show_bottom && h.state().bottom == Bottom::Performance);
    h.get_by_label("Code").click();
    steps(&mut h, 2);
    assert!(!h.state().show_bottom);
    h.get_by_label("Speed").click();
    steps(&mut h, 2);
    assert!(h.state().show_bottom && h.state().bottom == Bottom::Performance, "back by mouse after Code");
}

/// Each problem line shows its message after its end: one per line, made from the same problems
/// as the count, and made again when the text changes.
#[test]
fn e2e_problems_show_at_the_end_of_their_line() {
    let f = Fixture::new("line-end-problems");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    wait(&mut h, "two lints", |a| a.tabs[a.active].lints.len() == 2);
    steps(&mut h, 2);
    let lines: Vec<usize> = tab(&h).line_problems.1.iter().map(|p| p.0).collect();
    assert_eq!(lines, vec![5, 6], "the modifier lint on `fun UserCard`, remember on `val count`");
    assert_eq!(h.state().problem_count(), tab(&h).line_problems.1.len());
    // a new line above moves both messages down once the text is analysed again
    place_cursor(&mut h, "@Composable\nfun UserCard", 0);
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert!(tab(&h).text.contains("\n\n\n@Composable\nfun UserCard"), "Enter made a line");
    wait(&mut h, "analysed", |a| a.tabs[a.active].dirty_since.is_none());
    steps(&mut h, 2);
    let lints: Vec<usize> = tab(&h).lints.iter().map(|l| l.offset).collect();
    let lines: Vec<usize> = tab(&h).line_problems.1.iter().map(|p| p.0).collect();
    assert_eq!(lines, vec![6, 7], "lint offsets {lints:?}");
}

/// A new message of the same length at the same place replaces the old one.
#[test]
fn e2e_line_problem_messages_follow_a_new_message_of_the_same_length() {
    let f = Fixture::new("line-end-follow");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    wait(&mut h, "two lints", |a| a.tabs[a.active].lints.len() == 2);
    let at = tab(&h).text.find("Text(user.name)").unwrap();
    let shown = |h: &Harness<'static, App>| tab(h).line_problems.1.clone();
    for msg in ["Unknown foo", "Unknown bar"] {
        let t = h.state_mut().tabs.last_mut().unwrap();
        t.set_diagnostics(vec![(at, 2, msg.to_string())]);
        steps(&mut h, 2);
        assert!(shown(&h).iter().any(|p| p.0 == 8 && p.2 == msg), "{msg} on line 9: {:?}", shown(&h));
    }
}

/// A new line above a problem that keeps its offset (a space became a line break) moves its
/// message once the text is analysed.
#[test]
fn e2e_line_problem_messages_follow_a_new_line_that_keeps_offsets() {
    let f = Fixture::new("line-end-newline");
    let mut h = f.harness();
    open(&mut h, &f.path("app/src/main/java/com/demo/ui/UserCard.kt"));
    wait(&mut h, "two lints", |a| a.tabs[a.active].lints.len() == 2);
    steps(&mut h, 2);
    let shown = |h: &Harness<'static, App>| tab(h).line_problems.1.clone();
    // a leading space of `val count` (line 7) becomes a line break: same length, same offsets
    let key = tab(&h).line_problems.0;
    let t = h.state_mut().tabs.last_mut().unwrap();
    let i = t.text.find("    val count").unwrap();
    t.text.replace_range(i..i + 1, "\n");
    t.mark_edited();
    h.step();
    assert!(tab(&h).dirty_since.is_some(), "not analysed yet");
    assert_eq!(tab(&h).line_problems.0, key, "a keystroke that changes no problem lists none again");
    wait(&mut h, "analysed", |a| a.tabs[a.active].dirty_since.is_none() && a.tabs[a.active].lints.len() == 2);
    steps(&mut h, 2);
    let lines: Vec<usize> = shown(&h).iter().map(|p| p.0).collect();
    assert_eq!(lines, vec![5, 7], "the remember lint moved down with its line");
}

#[test]
fn e2e_find_in_files_ignores_letter_case_unless_match_case_is_on() {
    let f = Fixture::new("find-case");
    let kt = f.path("app/src/main/java/com/demo/Case.kt");
    let xml = f.path("app/src/main/res/values/case.xml");
    for p in [&kt, &xml] {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    }
    std::fs::write(&kt, "val toMutableList = 1\nval b = TOMUTABLELIST\nval c = tomutablelist\n").unwrap();
    std::fs::write(&xml, "<r><a n=\"toMutableList\"/><b n=\"TOMUTABLELIST\"/></r>\n").unwrap();
    let mut h = f.harness();
    let ctx = h.ctx.clone();
    let lines = |h: &mut Harness<'static, App>, word: &str, code_refs: bool| {
        h.state_mut().search_project(word.into(), code_refs, None, None, &ctx);
        wait(h, "search", |a| a.find_rx.is_none());
        let mut v: Vec<(&str, usize)> = h
            .state()
            .found
            .iter()
            .filter(|l| l.path == kt || l.path == xml)
            .map(|l| (if l.path == kt { "kt" } else { "xml" }, l.line))
            .collect();
        v.sort();
        v
    };
    let all = [("kt", 1), ("kt", 2), ("kt", 3), ("xml", 1), ("xml", 1)];
    assert!(!h.state().settings.find_case, "off by default");
    assert_eq!(lines(&mut h, "tomutablelist", false), all);
    // the switch is in the Find in Files window and is saved
    h.state_mut().run(Action::FindInFiles, &ctx);
    steps(&mut h, 2);
    h.get_by_label("Match case").click();
    steps(&mut h, 2);
    assert!(h.state().settings.find_case);
    assert!(comfort::Settings::load().find_case, "kept for the next start");
    assert_eq!(lines(&mut h, "tomutablelist", false), [("kt", 3)]);
    // usages always match the letter case, in code and in XML
    h.state_mut().settings.find_case = false;
    assert_eq!(lines(&mut h, "toMutableList", true), [("kt", 1), ("xml", 1)]);
}

#[test]
fn e2e_find_in_files_stops_at_5000_lines_inside_one_file() {
    let f = Fixture::new("find-cap");
    let kt = f.path("app/src/main/java/com/demo/Many.kt");
    std::fs::create_dir_all(kt.parent().unwrap()).unwrap();
    // 6,000 matches in one file, two on each line, of a word no other fixture file has
    std::fs::write(&kt, "zqxZQX\n".repeat(3000)).unwrap();
    let mut h = f.harness();
    let ctx = h.ctx.clone();
    h.state_mut().search_project("zqx".into(), false, None, None, &ctx);
    wait(&mut h, "search", |a| a.find_rx.is_none());
    assert_eq!(h.state().found.len(), 5000, "the cap holds inside one file");
    assert!(h.state().found.iter().all(|l| l.path == kt && l.text == "zqxZQX"));
    let offsets: Vec<usize> = h.state().found.iter().take(3).map(|l| l.offset).collect();
    assert_eq!(offsets, [0, 3, 7], "a hit on the same line keeps its own offset");
    let found: Vec<usize> = h.state().found.iter().map(|l| l.line).collect();
    assert_eq!((found[0], found[1], found[2]), (1, 1, 2), "two hits on one line, then the next line");
    assert_eq!(found[4999], 2500, "line numbers count on from the last hit");
}

/// A file of 20 lines with diagnostics at `marks` (a word to find, then a byte offset into it).
fn diag_file(name: &str, marks: &[(&str, usize)]) -> (Fixture, Harness<'static, App>, String) {
    let f = Fixture::new(name);
    let p = f.path("app/src/main/java/com/demo/Marks.kt");
    let text: String = (0..20).map(|i| format!("    val value{i} = compute({i}, \"label {i}\") // line {i}\n")).collect();
    std::fs::write(&p, &text).unwrap();
    let mut h = f.harness();
    open(&mut h, &p);
    steps(&mut h, 2);
    let diags = marks.iter().map(|(w, k)| (text.find(w).unwrap() + k, 2_u8, format!("problem at {w}"))).collect();
    let t = h.state_mut().tabs.last_mut().unwrap();
    t.set_diagnostics(diags);
    t.recolor = true;
    steps(&mut h, 2);
    assert!(tab(&h).lints.is_empty(), "only the diagnostics underline this file");
    (f, h, text)
}

/// The underlined text runs of the laid-out job, in order.
fn underlined(h: &Harness<'static, App>) -> Vec<String> {
    let job = &tab(h).cache.as_ref().expect("laid out").job;
    let mut runs: Vec<std::ops::Range<usize>> = Vec::new();
    for s in job.sections.iter().filter(|s| s.format.underline.width > 0.0) {
        let r = s.byte_range.start.0..s.byte_range.end.0;
        match runs.last_mut() {
            Some(l) if l.end == r.start => l.end = r.end,
            _ => runs.push(r),
        }
    }
    runs.into_iter().map(|r| job.text[r].to_string()).collect()
}

/// The text at each stored diagnostic range.
fn stored(h: &Harness<'static, App>) -> Vec<String> {
    let t = tab(h);
    t.diagnostics.iter().map(|d| t.text.get(d.0.clone()).unwrap_or("?").to_string()).collect()
}

/// The coloured sections' buffer: a full re-colour builds a new one (a galley can come back
/// from egui's cache for the same job, so it cannot tell).
fn sections_id(h: &Harness<'static, App>) -> *const egui::text::LayoutSection {
    tab(h).cache.as_ref().expect("laid out").job.sections.as_ptr()
}

/// Types `c` at `at`: the key frame, then one frame with no input must keep the colours (no full
/// re-colour because the marks moved), and the analysis has not run in between.
fn type_at(h: &mut Harness<'static, App>, at: usize, c: &str) {
    h.state_mut().tabs.last_mut().unwrap().goto = Some(at);
    steps(h, 2);
    h.event(Event::Text(c.to_string()));
    h.step();
    let before = sections_id(h);
    h.step();
    assert!(tab(h).dirty_since.is_some(), "not analysed yet");
    assert_eq!(sections_id(h), before, "the frame after a key keeps its colours");
}

/// An edit made by the app, not typed: `range` of the text becomes `with`.
fn edit(h: &mut Harness<'static, App>, range: std::ops::Range<usize>, with: &str) {
    let t = h.state_mut().tabs.last_mut().unwrap();
    t.text.replace_range(range, with);
    t.mark_edited();
    steps(h, 2);
}

/// After a full re-colour the underlines are still the same: the stored ranges moved too.
fn after_recolor(h: &mut Harness<'static, App>) -> Vec<String> {
    h.state_mut().tabs.last_mut().unwrap().recolor = true;
    steps(h, 2);
    underlined(h)
}

#[test]
fn e2e_a_cleared_glyph_atlas_lays_the_editor_out_again() {
    let (_f, mut h, _text) = diag_file("atlas-probe", &[]);
    steps(&mut h, 2);
    let quiet = sections_id(&h);
    steps(&mut h, 2);
    assert_eq!(sections_id(&h), quiet, "quiet frames keep the laid-out text");
    // as after epaint cleared its atlas: the probe galley comes back as a new one
    let fake = h.state().tabs.last().unwrap().cache.as_ref().unwrap().galley.clone();
    h.state_mut().tabs.last_mut().unwrap().cache.as_mut().unwrap().probe = fake;
    steps(&mut h, 1);
    assert_ne!(sections_id(&h), quiet, "a new probe lays the whole text out again");
    let again = sections_id(&h);
    steps(&mut h, 2);
    assert_eq!(sections_id(&h), again, "and then keeps it");
}

#[test]
fn e2e_underline_stays_on_its_word_when_a_key_is_typed_above() {
    let (_f, mut h, text) = diag_file("diag-above", &[("value7 ", 0)]);
    type_at(&mut h, text.find("    val value2").unwrap(), "x");
    assert_eq!(stored(&h), ["value7"]);
    assert_eq!(underlined(&h), ["value7"]);
    assert_eq!(after_recolor(&mut h), ["value7"]);
    assert_eq!(tab(&h).line_problems.1.len(), 1, "the problem is still listed");
}

#[test]
fn e2e_underline_grows_when_a_key_is_typed_inside_it() {
    let (_f, mut h, text) = diag_file("diag-inside", &[("value7 ", 0)]);
    type_at(&mut h, text.find("value7 ").unwrap() + 3, "x");
    assert_eq!(stored(&h), ["valxue7"]);
    assert_eq!(underlined(&h), ["valxue7"]);
    assert_eq!(after_recolor(&mut h), ["valxue7"]);
}

#[test]
fn e2e_underline_takes_a_key_typed_at_its_start() {
    let (_f, mut h, text) = diag_file("diag-start", &[("value7 ", 0)]);
    type_at(&mut h, text.find("value7 ").unwrap(), "x");
    assert_eq!(stored(&h), ["xvalue7"]);
    assert_eq!(underlined(&h), ["xvalue7"]);
    assert_eq!(after_recolor(&mut h), ["xvalue7"]);
}

#[test]
fn e2e_underline_keeps_its_end_when_a_key_is_typed_after_it() {
    let (_f, mut h, text) = diag_file("diag-end", &[("value7 ", 0)]);
    type_at(&mut h, text.find("value7 ").unwrap() + 6, "x");
    assert_eq!(underlined(&h), ["value7"]);
    assert_eq!(stored(&h), ["value7"]);
    // a full re-colour underlines each token a mark touches: the word is `value7x` now
    assert_eq!(after_recolor(&mut h), ["value7x"]);
}

#[test]
fn e2e_underline_follows_a_line_added_and_removed_above() {
    let (_f, mut h, text) = diag_file("diag-lines", &[("value7 ", 0)]);
    h.state_mut().tabs.last_mut().unwrap().goto = Some(text.find("    val value3").unwrap());
    steps(&mut h, 2);
    key(&mut h, Modifiers::NONE, Key::Enter);
    assert!(tab(&h).text.len() > text.len(), "a line was added");
    assert_eq!(stored(&h), ["value7"]);
    assert_eq!(underlined(&h), ["value7"]);
    assert_eq!(after_recolor(&mut h), ["value7"]);
    for _ in 0..12 {
        if tab(&h).text == text {
            break;
        }
        key(&mut h, Modifiers::NONE, Key::Backspace);
    }
    assert_eq!(tab(&h).text, text, "the added line was removed again");
    assert_eq!(stored(&h), ["value7"]);
    assert_eq!(underlined(&h), ["value7"]);
    assert_eq!(after_recolor(&mut h), ["value7"]);
}

#[test]
fn e2e_underline_comes_back_with_undo() {
    let (_f, mut h, text) = diag_file("diag-undo", &[("value7 ", 0)]);
    type_at(&mut h, text.find("    val value2").unwrap(), "x");
    key(&mut h, Modifiers::COMMAND, Key::Z);
    assert_eq!(tab(&h).text, text, "undone");
    assert_eq!(stored(&h), ["value7"]);
    assert_eq!(underlined(&h), ["value7"]);
    assert_eq!(after_recolor(&mut h), ["value7"]);
}

/// Diagnostics made for the text before a key arrive in the same frame as the key.
#[test]
fn e2e_new_diagnostics_in_the_frame_of_a_key_underline_their_word() {
    let (_f, mut h, text) = diag_file("diag-new", &[("value7 ", 0)]);
    h.state_mut().tabs.last_mut().unwrap().goto = Some(text.find("    val value2").unwrap());
    steps(&mut h, 2);
    h.event(Event::Text("x".into()));
    let t = h.state_mut().tabs.last_mut().unwrap();
    assert_eq!(t.text, text, "the key is not applied before the frame");
    t.set_diagnostics(vec![(text.find("value9 ").unwrap(), 1, "new".into())]);
    t.recolor = true;
    steps(&mut h, 3);
    assert_eq!(stored(&h), ["value9"], "made for the text before the key, moved over it once");
    assert_eq!(underlined(&h), ["value9"]);
    assert_eq!(after_recolor(&mut h), ["value9"]);
}

#[test]
fn e2e_two_overlapping_underlines_follow_a_key_above() {
    let (_f, mut h, text) = diag_file("diag-overlap", &[("compute(9", 0), ("compute(9", 3)]);
    type_at(&mut h, text.find("    val value2").unwrap(), "x");
    assert_eq!(stored(&h), ["compute", "pute"]);
    assert_eq!(underlined(&h), ["compute"]);
    assert_eq!(after_recolor(&mut h), ["compute"]);
}

/// Deleting across the start of an underline keeps the part that survives; the token it is in
/// is underlined, never the text before it.
#[test]
fn e2e_underline_keeps_its_rest_when_its_start_is_deleted() {
    let (_f, mut h, text) = diag_file("diag-cut", &[("value7 ", 0)]);
    let o = text.find("value7 ").unwrap();
    edit(&mut h, o - 3..o + 3, "");
    assert_eq!(stored(&h), ["ue7"]);
    assert_eq!(tab(&h).text[o - 4..o + 1].to_string(), "vue7 ", "`val value7` lost `al val`");
    assert_eq!(underlined(&h), ["vue7"], "the word the rest is in");
}

/// A deleted underline is empty, and an undo back to the text it came for brings it back.
#[test]
fn e2e_a_deleted_underline_comes_back_with_its_text() {
    let (_f, mut h, text) = diag_file("diag-gone", &[("value7 ", 0)]);
    let o = text.find("value7 ").unwrap();
    edit(&mut h, o..o + 6, "");
    assert_eq!(stored(&h), [""]);
    assert!(underlined(&h).is_empty(), "nothing is left to underline: {:?}", underlined(&h));
    edit(&mut h, o..o, "value7");
    assert_eq!(tab(&h).text, text);
    assert_eq!(stored(&h), ["value7"]);
    assert_eq!(underlined(&h), ["value7"]);
}

/// Two edits in one frame (one above, one below): an underline between them is never spread over
/// the text between the edits.
#[test]
fn e2e_two_edits_in_one_frame_never_spread_an_underline() {
    let (_f, mut h, text) = diag_file("diag-two", &[("value7 ", 0)]);
    let (above, below) = (text.find("    val value2").unwrap(), text.find("    val value15").unwrap());
    let t = h.state_mut().tabs.last_mut().unwrap();
    t.text.insert(below, 'y');
    t.text.insert(above, 'x');
    t.mark_edited();
    steps(&mut h, 2);
    assert_eq!(stored(&h), [""], "kept, collapsed: the edit span covers it");
    assert!(underlined(&h).is_empty(), "{:?}", underlined(&h));
}

/// An underline whose text is all deleted draws nothing, even when the edit joins the letters
/// around it into one word.
#[test]
fn e2e_a_deleted_underline_inside_a_joined_word_draws_nothing() {
    let (_f, mut h, text) = diag_file("diag-join", &[("value7 ", 2)]);
    let o = text.find("value7 ").unwrap() + 2;
    edit(&mut h, o..o + "lue7 = ".len(), ""); // "vacompute(7"
    after_recolor(&mut h);
    assert_eq!(stored(&h), [""]);
    assert!(underlined(&h).is_empty(), "{:?}", underlined(&h));
}

/// A two-byte letter typed above an underline with Problems open: the list reads moved offsets
/// and never cuts a letter.
#[test]
fn e2e_problems_list_survives_a_wide_letter_typed_above() {
    let (_f, mut h, text) = diag_file("diag-wide", &[("value7 ", 0)]);
    h.state_mut().open_bottom(Bottom::Problems);
    steps(&mut h, 2);
    for _ in 0..3 {
        type_at(&mut h, text.find("    val value2").unwrap(), "é");
    }
    assert_eq!(stored(&h), ["value7"]);
    h.get_by_label_contains("problem at value7"); // the row is drawn: no panic on a stale offset
}

/// A keystroke with diagnostics lists no line messages again (the list waits for an analysis).
#[test]
fn e2e_a_key_with_diagnostics_lists_no_line_messages_again() {
    let (_f, mut h, text) = diag_file("diag-list", &[("value7 ", 0), ("value9 ", 0)]);
    let key0 = tab(&h).line_problems.0;
    type_at(&mut h, text.find("    val value2").unwrap(), "x");
    assert_eq!(tab(&h).line_problems.0, key0, "no list rebuild on a keystroke");
}

/// UI-thread cost of the problems on a 5,000-line file with a problem on every other line: the
/// editor part of a frame at rest and the slowest one while typing. Builds on master too, so the
/// two can be compared: `cargo test --release e2e_problem_lines_frame_cost -- --nocapture`.
#[test]
fn e2e_problem_lines_frame_cost_on_a_5000_line_file() {
    let f = Fixture::new("problemperf");
    let big = f.path("app/src/main/java/com/demo/Big.kt");
    let text: String = (0..5000)
        .map(|i| format!("    val value{i} = compute({i}, \"label {i}\") // line {i}\n"))
        .collect();
    std::fs::write(&big, &text).unwrap();
    let mut h = f.harness();
    open(&mut h, &big);
    let diags: Vec<(usize, u8, String)> = text
        .match_indices("    val value")
        .enumerate()
        .filter(|(i, _)| i % 2 == 0)
        .map(|(i, (o, _))| (o + 8, if i % 6 == 0 { 1 } else { 2 }, format!("problem number {i} on this line")))
        .collect();
    h.state_mut().tabs.last_mut().unwrap().set_diagnostics(diags);
    let mid = text.find("value2502 ").unwrap();
    h.state_mut().tabs.last_mut().unwrap().goto = Some(mid);
    steps(&mut h, 5);
    let editor = |h: &Harness<'static, App>| {
        h.state().perf.last.iter().find(|(s, _)| *s == "editor").map_or(0.0, |s| s.1)
    };
    let mut rest: Vec<f32> = (0..40).map(|_| {
        h.step();
        editor(&h)
    }).collect();
    rest.sort_by(f32::total_cmp);
    let rest = rest[rest.len() / 2];
    let mut typing = 0.0f32;
    for c in "xyzxyzxyzx".chars() {
        h.event(Event::Text(c.to_string()));
        for _ in 0..3 {
            h.step();
            typing = typing.max(editor(&h));
        }
    }
    eprintln!("problem lines frame cost, 5000 lines: editor part median {rest:.2} ms; slowest while typing {typing:.2} ms");
    assert!(tab(&h).text.contains("xyzxyzxyzx"), "typed into the editor");
    assert!(rest > 0.0 && typing > 0.0, "the editor part was timed");
    assert!(!tab(&h).line_problems.1.is_empty(), "the problems were listed for their lines");
}
