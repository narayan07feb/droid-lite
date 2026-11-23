# Debugger (phase 1): design note

Status: design only, 23 Nov 2026. No code until the open branches are merged and the gate in "Spike first" passes.

## What it must do

Phase 1a (must have, the daily loop):

1. Attach to a running debuggable app on a device or emulator. Also start the app suspended ("Debug ▶ App"), so a
   breakpoint in `Application.onCreate` or the first Activity works.
2. Line breakpoints in Kotlin and Java source, toggled in the gutter, kept per project.
3. Pause, resume, step over, step into, step out.
4. Call stack per thread, with a thread picker. Clicking a frame opens its file and line.
5. Variables of the selected frame as a tree that opens on demand (`this`, locals, fields, arrays, collections).
6. Watches: expressions evaluated in the selected frame.
7. Detach leaves the app running and removes the adb port forward.

Phase 1b (after 1a passes its review loop): conditional breakpoints, hit counts, exception breakpoints (caught,
uncaught, by class), log-point (print without stopping).

Not in phase 1: hot swap / Apply Changes, memory view, coroutine view, native (C/C++) debugging.

## How the app is reached (same for both engines)

All of this is plain adb, which Droid Lite already drives (`src/device.rs`):

1. Find the process: `adb -s <serial> shell pidof <applicationId>` (a `:name` process has its own pid). Only a
   debuggable build answers on JDWP; `adb jdwp` lists the pids that do.
2. Start suspended (Debug ▶ App): `am start -D -n <component>`. The app shows "Waiting for debugger" until a
   debugger attaches.
3. Forward: `adb -s <serial> forward tcp:0 jdwp:<pid>`. adb prints the local port it chose. The port is bound on
   localhost only.
4. Detach: tell the engine to disconnect (this resumes the VM), then `adb forward --remove tcp:<port>`. Also remove
   the forward when the app quits or Droid Lite closes, so no forward is left behind.

## Engine: two options

### A. Reuse the JetBrains debug adapter shipped in kotlin-lsp (recommended, if the spike passes)

The installed kotlin-lsp (`~/.local/share/kotlin-lsp/kotlin-server-271.2085.0`) ships a Debug Adapter Protocol
(DAP) server:

- `plugins/dap-jvm` ("JVM DAP Core (Language Server)", id `org.jetbrains.ls.dap.jvm`). Its `plugin.xml` lists remote
  attach (`RemoteConfigurationType`, `JavaAttachDebuggerProvider`). It carries JetBrains' own JDI
  (`intellij.java.debugger.libraries.jb.jdi.jar`, with a `GenericAttachingConnector`).
- `plugins/kotlin-dap.lsp` ("Kotlin DAP Features"): Kotlin stepping, inline functions, coroutines and expression
  evaluation, with Android class loading for evaluation (`AndroidDexer`, `AndroidOClassLoadingAdapter`).
- `lib/language-server.dap.platform.jar`: `DapLauncherKt.startDapServer` starts the DAP server on a TCP port.

Droid Lite would be a DAP client: JSON messages with the same `Content-Length` framing as LSP, which `src/lsp.rs`
already reads and writes. Requests used: `initialize`, `attach` (host `127.0.0.1`, the forwarded port),
`setBreakpoints`, `configurationDone`, `threads`, `stackTrace`, `scopes`, `variables`, `evaluate`, `continue`,
`next`, `stepIn`, `stepOut`, `pause`, `disconnect`; events `stopped`, `continued`, `thread`, `output`,
`terminated`.

For: Kotlin-aware stepping and evaluation come from the same engine Android Studio uses; kotlin-lsp already knows
the project's sources; no JDWP code of our own.
Against: how a client starts this DAP server is not documented (it is an internal part of kotlin-lsp); it runs in
the kotlin-lsp JVM (memory); a kotlin-lsp update can change it; the installed build can expire.

### B. Our own small JDWP client in Rust (fallback)

JDWP is a simple binary protocol over the forwarded socket. Phase 1a needs about 25 commands: VirtualMachine
(Version, IDSizes, ClassesBySignature, AllThreads, Suspend, Resume, Dispose), ReferenceType (Signature, SourceFile,
Methods, Fields, GetValues, SourceDebugExtension), Method (LineTable, VariableTable), ThreadReference (Name,
Status, Frames, Suspend, Resume), StackFrame (GetValues, ThisObject), ObjectReference (ReferenceType, GetValues),
StringReference (Value), ArrayReference (Length, GetValues), EventRequest (Set, Clear for Breakpoint, Step,
ClassPrepare, Exception), and the Composite event.

For: no JVM; fits the code base (small dependency list; `src/classfile.rs` and `src/lsp.rs` are hand-written in the
same way); full control of threading and timeouts.
Against: Kotlin needs extra work we would own: inline functions (the SMAP in `SourceDebugExtension`), lambdas and
`$default` methods in synthetic classes, breakpoints in classes not yet loaded (ClassPrepare on the file's class
names, then match the line table), stepping that skips Kotlin's generated code. Expression evaluation for watches
is the hardest part: phase 1a would only show names and field paths (`user.address.city`), not general
expressions.

### Choice

Spike A first. If it passes, build on A. If it fails, build B with the narrower watches above, and say so in the
README limits. Both share the adb part, the UI, the breakpoint store and the tests at the UI level.

## Spike first (after the open branches merge)

The spike is a short script, not product code. It runs against one of our own debug game builds on a test phone,
under that phone's `studio/.phone-lock` (never an office app, never without the lock).

1. Find how a client starts the kotlin-lsp DAP server (`startDapServer`): an LSP command, a start flag or a
   setting. Record the exact call.
2. Start the app with `am start -D`, forward JDWP, send DAP `attach` with the forwarded port.
3. Set a breakpoint on a Kotlin line in `onCreate`, get `stopped`, read `stackTrace`, `scopes`, `variables`.
4. Step over and into one Kotlin lambda and one inline function; `evaluate` one expression.
5. `disconnect`; check that the app runs on and `adb forward --list` is empty.
6. Measure: time to first stop, step time, memory of the kotlin-lsp process.

Pass = steps 2 to 5 work. Anything else = option B.

## UI

- Toolbar: "Debug ▶ App" next to "▶ App" (installs and starts suspended, then attaches), and "Attach" (a picker of
  the debuggable processes on the chosen device, from `adb jdwp` and `ps`).
- Gutter: a click in the breakpoint lane toggles a breakpoint. Red dot = set and verified, hollow = set but not
  yet bound (class not loaded), grey = disabled. The current stop line gets a full-width highlight.
- Bottom panel: a new "Debug" tab (a new `Bottom::Debug`, next to Logcat). Left: threads and the call stack.
  Middle: variables tree. Right: watches. A row of step buttons on top.
- Keys: the Android Studio set (F8 step over, F7 step into, Shift+F8 step out, F9 resume, Cmd+F8 toggle
  breakpoint), active only while a debug session runs. Today F7 / Shift+F7 are next / previous change
  (`src/keymap.rs`), so those two keep that meaning when no session runs.
- The window thread never waits: the debug client runs on its own worker thread, like the index worker, and sends
  results to the UI over a channel. A variables tree only loads the rows that are open.
- Breakpoints are saved per project next to the other per-project settings. Their lines move with edits made in
  Droid Lite, like the problems list does.

## Tests

Unit (no device, run in the normal suite):

- Message codec: DAP (or JDWP) framing and parsing, from recorded transcripts, with split and joined reads.
- Session state machine: attach, stopped, step, continue, detach, app died, socket closed; against a fake server
  that replays a recorded transcript.
- adb parsing: `pidof`, `adb jdwp`, `forward tcp:0` output, a failing forward.
- Breakpoint store: toggle, save, load, line moves after an edit above it.
- Each new test is mutation-checked (delete the production line, the test must fail).

UI (headless, like the existing e2e screenshots): the Debug tab and the gutter at 1280, 1600 and 1920 widths, in
dark and light themes; no overlap, long names elided.

Device (ignored by default, run by hand under the phone lock): one ForgeByte game debug build. Debug ▶ App,
breakpoint in `onCreate`, step over / into / out, variables, one watch, detach. Then the forward list is empty and
the app is still running.

Perf: `scripts/perf_check.py` before and after; frame time while stopped with a large variables tree open.

## Risks

- The kotlin-lsp DAP is internal: its start path and messages may change with any kotlin-lsp update. Pin the build
  the spike used and check it on each update.
- The installed kotlin-lsp build can expire. Droid Lite should show "kotlin-lsp expired: update" instead of failing
  without a message.
- Memory: option A runs in the kotlin-lsp JVM, which is already large on a big project. Measure in the spike.
- ART's JDWP is slower than a desktop JVM, above all for method entry and step events. Use line breakpoints and
  step requests only, never method-entry events.
- Only debuggable builds can be attached. Release or R8-minified builds show a clear message, not an empty
  stack.
- Apps with more than one process (`:remote` services): the picker shows each process; one session per process.
- A forward left behind holds a local port. Remove it on detach, on app death and on exit.
- Shared test phones: device tests take that phone's lock first and follow the phone rules (no settings changes,
  volume stays 0).
