# Droid Lite

A light, Mac-first IDE for Android and Jetpack Compose code, written in Rust (egui).
It opens any Gradle Android project folder and indexes it in about a second:
a large app (578 modules, 11.7k files) takes 0.6 s.

## Install (Apple Silicon Mac)

1. Download `Droid-Lite-<version>-arm64.zip` from [Releases](https://github.com/narayan07feb/droid-lite/releases/latest).
2. Unzip it and drag **Droid Lite.app** to **Applications**.
3. The app is not signed with an Apple Developer ID, so macOS blocks the first open. Run this once in Terminal:

   ```sh
   xattr -dr com.apple.quarantine "/Applications/Droid Lite.app"
   ```

4. Open Droid Lite from Launchpad or Applications.

For a newer version, replace the app and run step 3 again.

## Run from source

```sh
cargo run --release -- /path/to/android/project
```

You can also press **Open project…**, or drop a folder on the window. The last project opens again on the next start. To work on two projects at once, press **+** next to the project name, ⇧⌘N, or Help → **New window…**: it asks for a project and opens it in its own window (a separate Droid Lite process, with its own tabs and builds).

To get a normal Mac app with the icon, run `scripts/bundle-mac.sh`, then copy `target/release/Droid Lite.app` to `/Applications`.


## VS Code and Cursor plugin

The same engine also runs as an extension for VS Code, Cursor and other VS Code based editors
(`vscode/`). It talks to `droid-lite serve`, a headless mode of this app (JSON lines over stdin and
stdout), so a feature fixed in one shows up in both. The extension is about 8 MB: the engine is
inside it, nothing else to install.

What it adds:

- **Compose preview** beside the editor: the preview icon at the top right of a `.kt` file, the
  Droid Lite sidebar or the status bar menu. Same renderer as the app, no Gradle run, drawn again on
  save. Unchanged files show their pictures at once from the preview cache.
- **Code links** above Kotlin and Java declarations: implementations, overrides, supertypes,
  expect/actual. Click one to jump or to see the list.
- **Compose stability** like the app: a coloured badge after each `fun` line and parameter line
  (stable, unstable, runtime, unknown), the reasons on hover.
- **Device tools**: screenshot, screen recording and logcat. The status bar button shows the
  connected phone and opens every tool; the Droid Lite icon in the left bar lists them in groups.
- **Test tools** (the same plugins as the app's Tests tab, [docs/PLUGINS.md](docs/PLUGINS.md)) in
  VS Code's Test Explorer: cases as a tree, ▶ in the gutter on a case's file, pass/fail, Stop, the
  run's log. The Droid Lite sidebar shows each plugin's live state, views, actions and links.
  Plugins in `~/.config/droid-lite/plugins/` and `<project>/.droid-lite/plugins/` show in both the
  app and VS Code; **Add test plugin…** in the sidebar links a tool's folder there. Run all with
  nothing picked never starts every device test: pick a case or group.
- **Pull requests**: it brings GitHub Pull Requests with it ("Created by me", "Waiting for my
  review", side by side diffs).

### Install the plugin

1. Build the `.vsix` (Mac with Apple Silicon):

   ```sh
   scripts/package-vsix.sh
   ```

   It builds the engine, runs the extension test and writes
   `vscode/droid-lite-darwin-arm64-<version>.vsix`.
2. Install it in one of these ways:
   - VS Code or Cursor: Extensions panel → `...` → **Install from VSIX...** → pick the file.
   - Terminal: `code --install-extension vscode/droid-lite-darwin-arm64-<version>.vsix`
     (Cursor: `cursor --install-extension …`).
3. Open the Android project folder (the one with `settings.gradle(.kts)`) and click **Trust** when
   VS Code asks. In Restricted Mode VS Code keeps the extension off, because it runs the engine and
   `adb`.
4. For a newer version, install the new `.vsix` the same way, then ⌘⇧P → **Reload Window**.

Good to know:

- VS Code has no Kotlin language without a Kotlin extension; the plugin works on `.kt` files anyway
  (it goes by file name). Add a Kotlin extension only for syntax colours.
- Turn off VS Code's own Gradle import for Android projects: it starts a Gradle daemon (several
  GB) on every folder open. In user settings: `"java.import.gradle.enabled": false` and
  `"gradle.autoDetect": "off"`.
- Settings: `droidLite.enginePath` (use another `droid-lite` binary), `droidLite.logcatHistory`
  (lines shown from before logcat starts, 500).

## Features

| Area | What you get |
|------|--------------|
| Keymaps | **Eclipse (macOS)** by default, or Android Studio (macOS): Help → Keymap. Help → Keyboard shortcuts lists every key. Eclipse: ⇧⌘T open type, ⇧⌘R open file, ⌘O outline, ⌘3 search everywhere, ⌘E recent, F3 or ⌘-click declaration, ⇧⌘G references, ⌥⌘W locate file, ⌃H find in files, ⌘L go to line, ⌘[ / ⌘] back and forward, ⌥⌘R rename, ⌥⌘L extract variable, ⇧⌘O organize imports, ⌘/ comment, ⌘D delete line, ⌥⌘↓ duplicate, ⌥↑/↓ move line, ⌃Space complete, ⇧⌘N new window |
| Find action | ⇧⌘A lists every command by name (rename, logcat, run app, focus mode…) with its shortcut; Enter runs it |
| Panels and focus | ⌘1 Project, ⌘4 bottom panel, ⌘9 Compose / Current changes slide in and out (also the three buttons at the left of the status bar). ⇧⌘F12 focus mode hides them all; ⌘1 / ⌘4 / ⌘9 from focus mode opens just that one. ⌃R runs the app on the device, ⌃⇧R the Gradle task |
| Notes | When a build or a test run ends and its tab is not on screen, a short note slides in at the bottom right (✓ or the failure, with the time). Click it to open the result. It goes after 5 s |
| Welcome screen | With no project open: an Open button and the last 8 projects |
| Indent guides and sticky header | Thin lines at each indent level. When you scroll inside a block, the lines that open it (class, fun, `Column {`, an XML tag) stay at the top of the editor; click one to jump there. Both read the indentation, so they work for Kotlin, Java, Gradle scripts and XML |
| Look and motion | Android Studio's new UI: project, branch and navigation left, search in the middle, Gradle task and device run right. Tabs slide their selection, buttons and rows fade on hover, jumps glide to their line. Motion draws frames only while it moves, so an idle window costs nothing |
| Find / replace | ⌘F bar above the editor: case and whole-word toggles, Enter / ⇧Enter (Eclipse ⌘K / ⇧⌘K, Android Studio ⌘G / ⇧⌘G) step through matches, Replace and Replace all, all matches highlighted |
| Smart typing | Enter keeps the indent (one level more after `{` `(` `->`), brackets and quotes close themselves, typing a closer steps over it, Backspace removes an empty pair, the matching bracket is highlighted |
| Format on save | Off until you turn it on in Settings. ⌘S then formats a `.kt` file with the project's own ktlint (through Spotless or the ktlint Gradle plugin; the build files must name its version, 1.4.0 to 1.8.0) and its `.editorconfig`. The file is saved as typed first, so a formatter that fails or is slow never holds a save; its answer is dropped when you typed on or quit meanwhile. A commit or build started right after ⌘S can still see the text as typed. Auto-save and `.kts` files are not formatted. No Gradle run: the ktlint jar (about 70 MB) is downloaded once from Maven Central and checked |
| ⌘ / Ctrl hover | Underlines the name and shows the declaration it means (read from the code around it, see "What a name means") and "N usages in M files" (the declaration itself not counted) with the first usage lines |
| Links above declarations | No gutter icons: a row of small grey links sits above each declaration (above its annotations), like VS Code's CodeLens. Each link is an icon with a count or a name, and its hover says what it is: implementations (↓ 2, "Implemented in 2 classes"; a `fun interface` counts its lambdas too), supertypes and overrides (↑ Repo), usages (🔗 5 above functions, properties and classes, counted in the background), ▶ Run test, ▶ Run preview on the device, Launcher activity, Kotlin Multiplatform's "Actual in androidMain, iosMain" / "Expected in commonMain", and the Hilt links. Click one to jump, pick or run. The rows get their own space, so the code never moves sideways; they are laid out once per change, not every frame. Colour swatches sit after their line. Go to implementations: Eclipse ⌘T, Android Studio ⌥⌘B. Right-click menu on any name |
| What a name means | ⌘-click, F3 / ⌘B, ⌘-hover, Find references, the usage counts and the Hilt links read each name like the compiler does, without a compiler: locals, parameters and lambda parameters first (a local shadows a member), then members of the implicit receivers (the enclosing classes with their supertypes and companion objects, `apply` / `run` / `with` lambdas, an extension function's receiver), then imports (explicit, `as` aliases, `*`), the file's package and nested classes. `receiver.name` is looked up in the receiver's type, read from declarations (`val x: T`, `val x = T()`, `by viewModels<T>()`, a function's return type, a use case's `operator fun invoke`, `as T`, `x ?: y`, `copy()`), and `it` / lambda parameters get the element type of `forEach` / `map` / `let` / `update` / `Enum.entries` or the parameter type of the function the lambda is passed to; then extension functions visible in the file whose receiver fits; then (smart casts) members of subtypes. Overloads are told apart by argument count, named arguments and known argument types; named arguments (`Foo(name = …)`, `x.copy(name = …)`) mean the constructor property; Java fields and methods are indexed, with statics reached through the class or unqualified in a subclass. Kotlin's property syntax for Java accessors works both ways, like kotlinc: `prefs.foo = x` means the Java `setFoo`, `prefs.foo` means `getFoo` (`isFoo` for a boolean; `getURL` is `url`, `getURLString` is `urlString`), `prefs.foo += 1` and `prefs.foo++` both (but when the value `foo` returns has an `operator fun plusAssign` (a member or a visible extension) whose parameter takes the right-hand side, `+=` calls that on the value and only the getter is read; a `plusAssign` that is not `operator`, or does not take it, does not count, and when a type cannot be read both accessors are kept), `Prefs::foo` both; a public Java field `foo` wins over `getFoo`; static, private and setter-only Java methods are no property. The choice is kotlinc's own (its `JavaSyntheticPropertiesScope`): a real, visible field or property of the receiver or a class above it wins over a synthetic property; else the getter nearest the receiver is taken and its setter is the one its name says exactly (`getURL` gives `setURL`, `isEnabled` gives `setEnabled`, so a child's `setUrl` is another method), looked up in the receiver and above; the same pairing finds the uses from either accessor. With several setters of that name (overloads) only one whose parameter is the getter's type (or a broader one that overrides a method above it) is the property's setter, and if more than one fits there is none. A Kotlin member extension property's Java getter takes the extension receiver as its argument, so `getSize()` and `getSize("abc")` are two properties, and `getSize("abc")` and `getSize(7)` are told apart by the argument's type. A Java `b.getSize()` / `b.setSize(3)` means the Kotlin property `size` (its `@get:JvmName` / `@set:JvmName` name when it has one); a private, `@JvmField` or `const` property has no accessors (Java reads its field), and a `private set` leaves no setter for Java (a `protected set` has one for a Java subclass or a class in the same package); Java's `Obj.INSTANCE` is the Kotlin object `Obj`. Not mapped yet: a top-level property through its file class (`FooKt.getX()`) and `@JvmStatic` accessors called on the class. When the type of a receiver cannot be read, the one project member of that name (or the one whose class the file names) is taken, else none; the same goes for property syntax (`every { prefs.foo = any() }` in a mocking lambda means `setFoo` only when the file names its class; a class name that is only in a comment is enough, so such a guess can be wrong, the same as for a plain member). The opened file is read on **one background worker thread** (never the window's thread): what each name means, where each of its declarations is used and its Hilt links, in short chunks; a newer request cancels an older one; results are kept per file and reused until the file or a file it depends on changes. The window never waits for the index: an edit's index change is queued and applied as soon as the worker is between chunks. Until the pass is done, ⌘-click falls back to the declarations of that name (imported and nearby first). On LargeApp (sample of 59 symbols, 428 places read by hand; 50 Hilt bindings checked against the generated Dagger graph): usages 100% precise, 99.3% found; ⌘-click goes straight to the right declaration 99.3% of the time; Hilt links match the graph for 49 of 50. Limits: names inside string templates are not read; an `it` whose type comes from a library call that is not modelled stays unknown; type-based overloads need the argument types to be readable; a big file's first pass takes a few seconds |
| Hilt links | Matched like Dagger matches them: by the full type (package included, `Lazy<T>` / `Provider<T>` are `T`) and its qualifier (`@Named("…")` or an annotation class marked `@Qualifier`). On a `@Provides` / `@Binds` function or an `@Inject constructor` class: "Injected in N places", each place at its parameter or field (constructor and `@Provides` / `@Binds` parameters, `@Inject` fields in Kotlin and Java). On an `@Inject constructor` class or `@Provides` function: "Dependencies: Repo, Api" opens the bindings they get; on an `@Inject` field: "Provided by provideRepo". A `@Binds` function provides its return type and takes its parameter; an `@IntoSet` / `@IntoMap` contribution goes to every `Set<T>` / `Map<K, V>` place; `@Assisted` parameters are not injected; production code does not see test source sets and test-support modules (`*-test`, `testing`), test code sees both, and a `release` source set gives way to the others. Limits: which test-support module a variant puts on its classpath (`debugImplementation`, `@TestInstallIn`) is not read from Gradle, so such a module's bindings are left out for production code; entry points and component scopes are not shown. Worked out on the background worker with the rest of the file, so the links appear a moment after the file opens |
| Kotlin Multiplatform | "Actual in androidMain, iosMain" above an `expect` declaration (click: its `actual`s, each with its source set, e.g. `androidMain · …`, `iosMain · …`), "Expected in commonMain" above an `actual` (click: the `expect`). Members of an `expect class` count too. Go to implementations (Eclipse ⌘T, Android Studio ⌥⌘B) jumps the same way. `expect` / `actual` are soft keywords: a variable or enum entry named `actual` stays a name |
| Compose stability | Inline badge after each `@Composable` (✓ skippable / ⚠ N unstable / ? unknown), and a hint on every parameter: a stable / unstable / runtime chip at the end of its line, or a coloured underline when several parameters share a line. Hover for the reason |
| Compile errors | Build (Eclipse ⌘B, Android Studio ⌘F9) compiles the file's module; errors and warnings from any Gradle run show as underlines in the editor and in Problems (all files) |
| Current changes | Right panel → Current changes: the files the branch / pull request changed against its base, uncommitted files (stage, unstage, commit), branch switch. Click a file name to open it in the editor; "Diff" shows its changes. The panel resizes freely: long branch and file names are shortened. On a PR branch it asks which PR this one is based on (open PRs from `gh`, or type `#123` or a branch), so a stacked PR shows only its own files; the choice is kept per branch. Revert on each file (asks first): an uncommitted file goes back to the last commit (a new file is deleted); a PR file goes back to the base version as an uncommitted change |
| Pull requests | Sidebar → Pull requests (through `gh`): Your PRs, Awaiting your review, Approved (✓ and the number of approvals). Click a PR for its files; a file's diff opens beside the editor, side by side. **Check out** on a PR switches the project to its branch (`gh pr checkout`, off the UI thread); the branch name, tree, git colours, open files, Current changes and the list follow. It refuses, and says why, when tracked files have uncommitted changes (it lists them; commit or stash first: nothing is stashed for you; untracked files, also inside submodules, do not count), when editor tabs have unsaved edits (save or discard first), during a rebase, merge, `git am`, cherry-pick, revert or bisect (finish or abort it first), on a detached HEAD with commits no branch or tag has (create a branch first), while a Gradle build, a test run or a preview draw runs (wait for it), when the PR changes ignored files you have on disk, like `local.properties` (move or back them up first; skipped when `gh pr diff` cannot list the PR's files), and when `git status` fails. File lists are relative to the project, also when it sits in a folder of a bigger repository. While a checkout runs, editors are read-only and saves, auto-save, Gradle runs, test runs, preview draws and Git commands wait for it. gh never prompts (no terminal) and is stopped after 120 s (SIGTERM, so git can remove its `index.lock`, then SIGKILL after 5 s; the note says to run `git status`, as the tree may be half switched). After a successful checkout, tabs without edits whose file the PR's branch does not have close. After a failed checkout the branch name and Current changes still refresh (gh may have switched first). When a submodule now points at another commit, the note says to run `git submodule update`. The PR whose last commit is HEAD shows ● current (by commit, so a fork's `main` is not mixed up with yours); it follows commits and branch switches with the next Current changes refresh. Opening another project drops the list and any reply still on its way, and stops a running checkout (a new one in that project waits until it has ended); quitting stops it too. Needs `gh` signed in (`gh auth login`) |
| Find references | ⌘-click (or F3 / ⌘B) on a declaration opens a usages dropdown at the cursor, like Android Studio: `File.kt:line` and the code per usage, ↑ ↓ Enter to open, Esc to close, "Open in Find panel" for the full list; a single usage opens straight away. Filters in the dropdown and the Find panel, saved with the settings: **Hide tests** (`test`, `androidTest`, `commonTest`, `iosTest`… source sets, `*-test` / `test-*` modules, `*Test` / `*Spec` files), **Hide imports**, **Hide XML**, and a path box (`feature/` keeps only those paths, `-android-test` hides them). Every code reference in the project (strings and comments skipped) plus XML layouts and the manifest, with a count per file. Only places that mean that declaration count (see "What a name means"): `cache.insert()` is not a usage of `UserDao.insert`, an overload with other arguments is not either, and a call through a subclass that overrides it counts (⌘-click on it goes to the override); overrides and other declarations of the name do not count. A Java getter or setter also finds the Kotlin property syntax that calls it, and a Kotlin property its Java `getX()` / `setX()` calls; uses of a property or accessor are grouped in the Find panel like Android Studio (the dropdown at the cursor stays one flat list): **Write** (`x.foo = v`, `setFoo(v)`), **Read and write** (`+=`, `++`), **Read**, and Other (the declaration, XML, named constructor arguments). A **word index** keeps which identifiers each code file spells, so a search reads only the bodies of the files that can use the name (it still checks each closed file's size and times, and a name that is not one plain word, such as a backticked one with a space, turns the filter off for that search): it is read on its own thread in chunks after a project opens (waiting while mac-guard says memory is critical), reads again what changes on disk (saves, branch checkouts), and is saved per project and commit in `~/Library/Caches/droid-lite/words` (`DROID_LITE_CACHE_DIR/words` when set): a copy is written right after the first reading of a project whose saved copy lacked files, and after later changes (a save, a checkout, a deleted folder) once the queue of files to read has drained and 30 seconds pass without a new report (so a long checkout saves its copy 30 seconds after the last file is read; changes made less than that before the project closes are read again on the next open; what a search alone learns about a file schedules no save), named by the project's commit; a copy bigger than 200 MiB is not written, a copy is decoded only up to an estimate of 256 MiB of memory (one estimate for the saver and the loader, charged from each field before it is made; a larger one is ignored and the files are read), and a save is refused when its copy would cost more than that to read back (the earlier copy stays and nothing is removed), and not while mac-guard says memory is critical (it is read when memory clears, so a reopen under pressure still reads no file whose stamp matches); a copy is chosen only when a project opens: reopening the project at a commit uses that commit's copy (or, when it has none, the project's most recently used copy, checked file by file), while a checkout made in the app with the project open keeps the running index and reads again the files the watcher reports as changed (so a checkout back to a commit that has a copy does not load it until the project is opened again). Old copies are removed when a copy is saved: that project keeps its 3 most recently used (another project's are cut when it saves), and for all projects a copy not used for 30 days goes, (a reopen counts as a use), and the oldest finished copies go past 200 MiB in all. The words no file spells any more are dropped from a copy when they are more than a quarter of its dictionary. A reopen reads again only the files whose stamp moved (size, modification and change times, inode); a file whose modification or change time is within 2 seconds of being read is always read again (setting a modification time back does not set the change time back), as a same-size edit in the same clock tick would keep the same stamp, and one that changes while it is read is not trusted; a tool that rewrites a file to the same size and sets its times back is not seen. Open tabs always use their unsaved text. A file the index does not hold yet, holds with a stamp it cannot trust, or whose index is busy (a chunk or a save has it) is read, so the index makes a search faster, not different (the one limit: a file edited in the moments between a search's check of its size and times and its decision to skip it is missed by that search; the next one sees it); while the index is first loading, reading or paused the status line says so when a search starts (only the first reading of a project is reported: later refreshes after a checkout, and a busy moment of a ready index, are not, and it is not updated while the search runs). A save does not remap the live index, so words that no file spells any more stay in memory until the project is opened again (the saved copy drops them only when they are more than a quarter of its dictionary, see Known limits). The usage counts above declarations and the ⌘-hover count use the same reading. Rename (without kotlin-lsp) still uses the older rule (receiver type written in the file); places that look like another declaration start unticked. kotlin-lsp adds what it finds, so a project it is still importing never shows an empty list |
| Project tree | Two views with a switch, remembered per project. **Android** (like Android Studio): per module `manifests`, `kotlin` with packages as dotted names, `res`, one group per source set (`kotlin (test)`, `kotlin (commonMain)`, `kotlin (iosMain)`). **Project**: the real folders without the `src/` level, single-child chains joined (`kotlin · com.app.feature`). Modules nest by Gradle path (`:feature:lending:data` → feature › lending › data), tests are green, platform source sets blue. **Filter files** at the top lists matching files with their folder |
| Locate file | ⌖ on the Project header, Eclipse ⌥⌘W, Android Studio ⌥F1, or right-click → Locate: opens the folders down to the open file in the Project tree and scrolls to it. The open file is always selected in the tree |
| Editing | Kotlin/Java colours, SF Mono, line numbers, current-line highlight, tabs, ⌘S save, ⌘W close tab. Closing the window while tabs have edits auto-save will not write (their file changed or was deleted on disk, or auto-save is off) asks first: Keep my version (save), Keep a copy and close (the edits go to local history), or Cancel. Opening another project (Open project…, a recent project, a dropped folder) first lets auto-save write what it writes; tabs still unsaved ask the same way: Save, Keep a copy and switch, or Cancel (the current project stays open). A quit or switch that does not ask (a forced one) still puts unsaved edits in local history, and so do closing an edited tab of a deleted file, Reload from disk, Revert, restoring a local history version and undoing a refactor over newer typing. When a copy cannot be kept (the history folder is read-only, no settings folder), the window, the project, the tab or the edits stay, with "Could not keep a copy of <file>: <error>"; a forced quit then writes the edits to `~/Library/Application Support/droid-lite/unsaved/` (and says so on stderr). ⌘S writes a temp file next to the file, syncs it and renames it over the file (same permissions; a read-only file stays unwritten), so a full disk never leaves half a file; the version on disk goes to local history first, and when that copy fails while the disk has another version, nothing is written. ⌘S on a tab without edits whose file changed on disk writes nothing ("File changed on disk; reload or keep yours"). A file that turns unreadable or not UTF-8 on disk keeps its tab's text, with a bar. Crash backup: unsaved edits go to the `unsaved/` folder every 30 s (only when they changed), on SIGTERM and SIGINT and when the app panics; the next start puts them back in their tabs ("Recovered unsaved edits for …"). Local history keeps 40 versions per file for 14 days and 200 MB in all (oldest first, also of deleted files) |
| Autocomplete | Project symbols and keywords as you type (⌃Space to force). Adds the `import` for you. Type-aware items come from kotlin-lsp when it is installed and turned on in Settings |
| Library symbols | The project's dependencies (and theirs, from the `.pom` files) are read from the Gradle cache for Go to class, Go to symbol and autocomplete: full declarations from source jars, class names and Kotlin top-level functions from jars and aars. Each artifact is read once and kept in `~/Library/Caches/droid-lite/libs` (Gradle never changes a downloaded artifact), so the next start takes about 0.2 s instead of about 5 s on a large project. A changed file is read again. Delete that folder to start fresh |
| Compose analyser | The UI call tree of each composable. Parameter stability from skydoves' compose-stability-analyzer (`stabilityDump`) or Compose compiler reports, with a local guess when there is neither. Compose checks: `modifier` rules, naming, `mutableStateOf` without `remember`, effects without keys, `collectAsState` vs `collectAsStateWithLifecycle`, ViewModel parameters |
| Preview render | The Compose panel draws every `@Preview` of the open file (Light and Dark, font scales, sizes, like Android Studio), when the file opens and on save. No Gradle run: a warm preview worker compiles the file and the project code it needs, and renders with layoutlib. The renderer (14 jars and layoutlib's data) is taken from the Gradle cache when it is there, else downloaded once in the background (about 175 MB, checksums checked, the card shows the progress); offline and missing, the card names what is missing. The project's own libraries come from the Gradle cache, so a project must have been built once. First picture about 25 s, then a few seconds. Preview cache: an unchanged file shows its pictures at once; at most 20 pictures, none older than 30 minutes |
| Refactor | Rename (⇧F6) with a preview of every change; you can untick lines. kotlin-lsp does the rename when it runs, else a code-only text search (strings and comments are skipped). It also renames `Old.kt` when the class matches the file. Extract variable (⌥⌘V), optimize imports (⌃⌥O, keeps the order), and undo the last refactoring from the Refactor menu |
| Files on disk | The project folder is watched. An open file without edits reloads by itself; with edits you choose Reload or Keep mine. New and deleted files update the tree and the index. New stability dumps and compiler reports load by themselves |
| Git (GitLens-style) | Grey "author, time • summary" after the cursor's line; hover for the full commit, click for its diff. A blame column with author and age per block (Current changes tab → Blame column). The Current changes tab lists every commit that changed the open file (follows renames). Blame uses the editor text, so unsaved lines show "Not committed yet". Change bars next to the line numbers (green added, blue changed, red deleted): bright for changes not committed yet (click to revert one), dim for what this branch changed since its base, the parent branch or PR set in the Current changes tab (else develop / main), so committed PR work stays visible |
| Diff in the editor | The **Diff** checkbox at the right of each editor tab's header (or ⌃⇧D, or Find action → Toggle diff) splits the tab in two: the older version on the left (read-only, with its own line numbers) and the file on the right, still the normal editor. Added lines are green, removed lines red, changed lines blue with the changed words marked; grey spacer rows keep matching lines side by side, and both sides scroll together (also with the wheel over the left side). **Compare with** picks the older version: Last commit (the file at HEAD; a new, untracked file shows every line as added) or PR base (where the branch left the base the Current changes tab uses). The highlights follow your typing (compared again 150 ms after a pause, off the UI thread). Files over 20,000 lines show a note instead. The choice is per tab and comes back with the session. Disabled (with the reason on hover) outside a git project and for library sources; during a checkout the editor side is read-only like every editor |
| Run on a device | Device picker, build variant picker (`debug`, `release`, custom build types × product flavours, read from the app module's build file and kept per project) and **▶ App** in the toolbar: installs the picked variant of the app module on the picked device (`:app:installDebug`, `:app:installFreeRelease`… with `ANDROID_SERIAL`), starts its launcher activity, and opens Logcat on `package:mine`. **Run task** next to it runs any Gradle task |
| Screenshot and screen recording | **📷** and **⏺** next to the device picker. A screenshot (`screencap`) or video (`screenrecord`, 3 minutes at most, no sound) of the picked device is saved to `~/Desktop` (or `DROID_LITE_CAPTURE_DIR`). A small window shows it, with **Copy** (the image to the clipboard) and **Show in Finder**. A recording is stopped by its own pid, pulled to the Mac, and only that one file is deleted from the device |
| Compose preview on a device | "▶ Run preview on the device" above each `@Preview`: installs the debug app and opens just that preview with `androidx.compose.ui.tooling.PreviewActivity`, like Android Studio's "Run preview". The app module needs `debugImplementation("androidx.compose.ui:ui-tooling")`; the message says so when it is missing |
| ▶ on JUnit tests | "▶ Run test" above each `@Test` function and each class with tests, in `test` / `androidTest` source sets. Unit tests run `:module:test<Variant>UnitTest --tests com.app.FooTest.method` (plain `test` in a non-Android module); `androidTest` runs `connected<Variant>AndroidTest` for that class or method on the picked device. When the Build tab is not on screen, a note says "Tests passed" or "2 tests failed" |
| Quick fixes (⌥Enter) | On a Compose check: wrap `mutableStateOf` in `remember { }`, add `modifier: Modifier = Modifier` (as the first optional parameter, before a trailing lambda), default a Modifier parameter, give an effect the key `Unit`, use `collectAsStateWithLifecycle()`. Also: convert `{ return x }` to an expression body, import a class or function the file does not know yet (from the project or a library), and extract a string resource: a string in a composable becomes `stringResource(R.string.x)` (with `import <namespace>.R` when needed), a `text` / `hint` / `contentDescription` attribute in XML becomes `@string/x`; the string goes into the module's `src/main/res/values/strings.xml`. Each fix adds its imports. Also in the right-click menu |
| Live templates | In Kotlin files, type the name and press Tab (or pick it in the completion list): `comp` @Composable function, `prev` @Preview, `vm` ViewModel, `rem` `var x by remember { mutableStateOf() }`, `le` LaunchedEffect, `col` / `row` / `box`, `lazy` LazyColumn with `items`, `logd`, `tag`, `toast`. The cursor goes where the name goes, and the imports are added |
| New Kotlin file | ⌘N, the **+** on the Project header, or right-click a file in the tree → New Kotlin file here: Composable screen (with a preview), ViewModel (with a UI state class), class, data class, interface, object, enum, Activity (Compose; also added to the module's manifest), Fragment, or an empty file. The package comes from the folder |
| Android icons | Files in the tree, on tabs and in the filter list show what they hold: Activity, Fragment, ViewModel, Service, Receiver, Application, Room DAO / database, composables, tests, interface, object |
| Manifest links | A link above each Activity, Service, Receiver, Provider or Application class that a manifest declares ("Launcher activity" for the one with the launcher intent filter). Click it to open its entry in `AndroidManifest.xml` |
| Merged Manifest | The **Merged Manifest** button on a manifest tab (or a module's `build.gradle` when the module has no source manifest) shows the AGP-merged XML read-only, coloured by where each element and attribute came from; click a link to open the contributing manifest. It reads the build's own merger report, so build the selected variant first (Build in this view runs that variant's manifest task). A report restored from another checkout is mapped into this one only when the report's own module manifest proves the old checkout prefix, and a record maps only if it starts with that prefix and lands on a local module's default source manifest or merged output; anything else stays an outside, read-only file |
| Crash note | While Logcat streams (its tab is picked, even when the bottom panel is hidden), a crash of your app (`FATAL EXCEPTION`) shows a note: "App crashed: NullPointerException: … at Home.kt:42". Click it to open that line |
| Lint and detekt in Problems | After a Gradle run (`lint`, `detekt`, or any task that runs them), the reports it wrote (`build/reports/lint-results-*.xml`, `build/reports/detekt/*.xml`) show in Problems and as underlines, as `[lint HardcodedText] …` / `[detekt LongMethod] …`, errors and warnings apart. Only reports written by that run are read, so old ones never come back |
| Translations | Project menu → Translations…, or the action palette: every string resource × every `values-xx` folder in one table, with a filter and "Only missing". Missing ones are red; `translatable="false"` strings show "not translated". Click a cell to edit it; Enter saves it in that folder's `strings.xml` (a new entry goes into `res/values-xx/strings.xml` next to the default one). `'`, `&` and `<` are escaped for you |
| Emulators | The device picker lists your Android Virtual Devices (read in the background with `emulator -list-avds`); click one to start it. `DROID_LITE_EMULATOR` picks another emulator binary |
| Deep links | Device picker → Open a deep link…, or the action palette: the links from the manifests' `VIEW` intent filters (`demo://home`, `https://demo.app/item`), or any link you type, opened in the app on the picked device (`am start -W -a VIEW -d '…' <package>`) |
| Logcat | Bottom **Logcat** tab, like Android Studio: device picker (USB or `adb connect`), live log with the last 2,000 lines, columns time / pid-tid / tag / app / level, Android Studio colours. Filter: `package:mine` (the project's `applicationId`s), `package:com.x`, `level:warn`, `tag:OkHttp`, `-tag:chatty`, free text. Pause, Scroll lock, Clear. Click a stack-trace line (`at …(File.kt:42)`) to open the file at that line. Keeps 50,000 lines. `adb` runs only while the tab is open, and never clears or resizes the phone's log buffer (Clear clears only the view), so other tools reading the same phone are not disturbed. `DROID_LITE_ADB` picks another adb |
| Terminal | Bottom **Terminal** tab: your own login shell (`$SHELL`) in the project folder. It starts when you first open the tab, keeps running while another tab shows, and ends when you open another project or quit, with what runs in it (a job you detached with `nohup` or `disown` goes on). Full screen programs such as `vim`, `less` and `top` work. Drag to select, ⌘C and ⌘V to copy and paste, the wheel for the last 10,000 lines. With the keyboard in the terminal, every key goes to the shell except the ⌘ ones (so ⌃R searches the shell history), and the ⌘ keys that edit the open file do nothing (⌘S still saves it). The app never saves the screen text. One terminal per window; links are not clickable, and programs do not get mouse clicks. `DROID_LITE_SHELL` picks another shell |
| Gradle | Run any task (`assembleDebug`, `installDebug`, …), see the output live, and click `e:` compiler errors to open them |
| Performance | Bottom **Performance** tab: a graph of the last 240 frame times (lines at 16.7 ms and 100 ms; hover a bar for its slowest part), the median and slowest frame, the app's memory (as Activity Monitor shows it), how long the project took to open, and the time of each part of the last frame. A frame over 100 ms is also reported in the status bar |
| Test plugins | Bottom **Tests** tab for any test tool that follows the plugin format ([docs/PLUGINS.md](docs/PLUGINS.md)): its cases as a tree with a filter and ▶ per case or group, live pass / fail, results that open their file or link, the run's log, a live state panel (for example the phone and screen of a device test), extra views (failures, …), action buttons and links. A "▶ Run …" link also shows above lines a case names. To add one, press **Add plugin…** in the Tests tab and pick the tool's folder (its `plugin.json` or `droid-lite-plugin/` folder); a project can also ship plugins in `.droid-lite/plugins/<name>/` |

## kotlin-lsp (live errors, type-aware completion)

Off by default, because kotlin-lsp runs a Gradle sync of the project when it starts (a Gradle daemon, and
writes to the project's `.gradle` folder). Turn it on in Settings (⌘,). Droid Lite then starts JetBrains'
kotlin-lsp when a Kotlin or Java file opens, if it finds one (`kotlin-lsp` on the PATH, in
`/opt/homebrew/bin`, or in `~/.local/bin`), with its heap capped (Settings, default 2g).
`DROID_LITE_LSP="cmd args"` picks another server.

kotlin-lsp's own sync builds the generated code of every build variant, which on a large app costs like a
full build. Droid Lite limits it to the variant picked in the toolbar ("Sync only the picked build variant"
in Settings, on by default). It gives that one sync a small Gradle script (`src/one_variant.gradle`) that
switches off the tasks of the other variants: your build files and normal builds do not change. The variant
and the setting are read when kotlin-lsp starts: after another pick, turn kotlin-lsp off and on.

A module without that variant keeps its variants of the same build type and the one kotlin-lsp would show,
or all of them when no build type fits. The script knows a variant's tasks by their names, and only in app
and library modules; other Android modules (test, dynamic feature, multiplatform library) sync every variant.

When the first limited sync fails, Droid Lite starts kotlin-lsp once more without the limit and says so in
the status line; a later failed sync (a half-typed build file) only shows there. If generated code is
missing, turn the option off.

Install with `brew install JetBrains/utils/kotlin-lsp`. If Homebrew refuses (it needs the newest
Xcode command line tools), install the standalone build instead:

```sh
# from https://github.com/Kotlin/kotlin-lsp/releases: the macOS arm64 .sit (a zip), checksum checked
unzip kotlin-server-<version>-aarch64.sit -d ~/.local/share/kotlin-lsp
ln -sf ~/.local/share/kotlin-lsp/kotlin-server-<version>/bin/intellij-server ~/.local/bin/kotlin-lsp
```

## How it works

- `lexer.rs`, `kotlin.rs`: a token scanner for Kotlin declarations. The tree-sitter Kotlin grammars misread
  `@Preview(...) private fun`, which Compose code uses everywhere, so the scanner works on tokens and brace depth.
- `index.rs`: the symbol index, fuzzy search (nucleo) and definition lookup; `Shared` lets the worker read it while the window queues changes.
- `resolve.rs`: what a name means (scopes, imports, receiver types, overloads), usages, and the Hilt graph; `app/xref.rs`: the one background worker that runs it per opened file.
- `src/accuracy.rs`: the accuracy check against a real project (its expected lists are kept outside this repository).
- `compose.rs`: the UI tree, Compose checks and stability.
- `refactor.rs`: rename search, optimize imports, extract variable.
- `git.rs`: blame, history and commit diffs from the `git` command.
- `watch.rs`: the folder watcher.
- `gradle.rs`, `lsp.rs`: Gradle runs and the LSP client.
- `plugins.rs`, `app/tests_ui.rs`: test plugins (the contract is in [docs/PLUGINS.md](docs/PLUGINS.md)) and the Tests tab.
- `app.rs`, `app/`: the window, the refactoring UI and the reload logic.

`cargo test -- --test-threads=1` runs the unit tests and end-to-end tests. The end-to-end tests drive the real
app with key presses and clicks (egui_kittest) on a fixture project with git history, a fake `gradlew` and a fake
Kotlin LSP (`tests/fixtures/fake_lsp.py`). They cover navigation, completion with imports, save, the Compose panel,
preview render, Gradle errors, rename/extract/optimize imports and undo, reload on disk change, git blame and history,
LSP completion/diagnostics/rename, test plugins (add, run from the list and the links above lines, views, actions, live state, remove), and a memory test that repeats real work 15 times and fails if the live heap grows.

## Performance checks

`droid-lite --bench <project>` times opening, indexing and each search
(`--features memstats` adds the memory each step keeps).

`scripts/perf_check.py <old-ref> [<new-ref>]` compares two versions: it builds both (kept in `target/perf`),
runs `--bench` on your project several times with the order swapped each round, and fails when a step is
more than 15 % and 2 ms slower, or keeps more than 5 % and 2 MB more memory.

Run it on every push with the pre-push hook:

```sh
git config core.hooksPath scripts/hooks
git config droidlite.perfProject /path/to/android/project
```

The hook checks only pushes that change `src`, `Cargo.*` or `assets`, and skips new branches.
`git push --no-verify` skips it once.

`DROID_LITE_SHOT=out.png` saves a window screenshot once indexing is done, then quits.
Use it with `DROID_LITE_OPEN=<file>`, `DROID_LITE_SEARCH=<query>` or `DROID_LITE_BLAME=1` for UI checks.

## Limits (v0.1)

- Live preview while you type is not built: previews draw on open and on save. Code that only Gradle generates (data binding, view binding, BuildConfig, KSP) cannot compile in the preview; the card shows the error.
- Without kotlin-lsp there is no member completion after `.`, and no live errors while you type: compile errors show only after a Build (Gradle).
- No debugger, Layout Inspector or emulator manager yet.
- Rename without kotlin-lsp matches by name, so two different symbols with the same name both show up in the preview. Untick the wrong ones.
- Format on save does not read style settings written in Gradle code (Spotless `editorConfigOverride`, the options of a `ktlint { }` block), only `.editorconfig`, and adds no license header.
- Optimize imports does not sort imports. This avoids fights with ktlint's import order.

### Known limits of Find References and the word index

These are unusual spellings, races that need exact timing, and sizes no normal project reaches. Each is rare and costs a missed or slower search, never an edit.

- A file edited in the few milliseconds between a search's check of its size and times and its decision to skip it is missed by that one search (it is checked again just before the skip, so only an edit in the instant after that is lost); the next search sees it.
- A saved copy is read back only if its decoded size, counted by one estimate used by both the save and the load, is within 256 MiB. A project that would need more (tens of thousands of files that all spell the same thousand names, or a path of megabytes) saves nothing new and keeps its last copy, and every open reads the files again.
- A very large pass (hundreds of properties in one class over tens of thousands of files) compares each file's words with the wanted names in one pass per file; it is not sub-linear, and a pass takes a few seconds on such a project.
- A candidate file is split into its words twice in one search (once for the word filter, once for the resolver's token pass); the cost is linear in its size.
- Find References from a Java method does not list a call written with an `import … as` alias (Go to Declaration follows it).
- An acronym in a property name is tried up to 16 capitals and 128 characters; longer ones get their plain getter and setter names only.
- Words that no file spells any more stay in the running index until the project is opened again; the saved copy drops them once they are more than a quarter of its dictionary (a smaller share stays in the copy and comes back on a clean reopen).
- Another project's saved copies are pruned when that project saves, and by age and total size at any save.

## Merged Manifest: known limits

- A project whose build script moves the manifest (`manifest.srcFile`) is never remapped from another checkout; its contributors open as outside, read-only files.
- A report restored from another checkout is mapped only when the module's own manifest record proves the old prefix. A dependency record in a report whose own manifest is local is not mapped.
- The second freshness check after a contributor is read is not covered by a test (the window is a few milliseconds).
- Whether a module has no source manifest is found on a worker and cached for three seconds, so a manifest created by hand shows its merged button after that time, and a build script's button shows a frame after its tab opens.
- Dependency chains longer than 128 modules, and loops through other spellings of the same path, end the load with "could not be read".
- Windows paths are not handled.
- A superseded load is cancelled between modules, not inside the parse of one very large report.
- The 400-module scale test runs the loader directly; it does not drive the editor jump through the UI worker.
- Repeated elements that one report record covers (for example many `<data>` merged into one filter) are linked only when the contributor's source has the same number of such siblings; otherwise they stay unlinked rather than pointing at the first one. On a large app this leaves a few hundred deep-link spans without a link.
- A build script newer than the merge makes it stale only when its content differs from what an earlier open of the view saw (scripts are hashed, not parsed). On the very first look at a project a newer script is trusted only when it mentions no source set or manifest setting (`srcFile`, `sourceSets`, `manifest { }`); one that does makes the merge stale until a build is newer.
- A dependency's manifest task run again after the app's merge keeps the app's links only when an earlier open of the view saw the same dependency output (its merged XML and report are hashed); on the first look after such a rerun the view asks for a build.
- Variant discovery reads the module's build script on a worker, at most every three seconds; until the first reading is in, the view loads the app's variant and starts again when the module does not have it.
- Several superseded loads can briefly overlap (the old one stops at the next module).
