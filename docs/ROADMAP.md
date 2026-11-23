# Droid Lite roadmap

Agreed 23 Nov 2026. Goal: Droid Lite has the Android Studio tools used in a normal working week. It does not aim
for full Android Studio parity.

- Who it is for first: daily Android work on a large office project, then the ForgeByte games.
- Scope: the tools opened in a normal week. Tools nobody opens weekly are left out.
- First tool: the debugger.
- Reuse engines that already exist (kotlin-lsp, JDWP, adb, Perfetto, apkanalyzer, bundletool, ktfmt). Do not
  rewrite them.

Every phase ends with a fresh-reviewer loop (stop at the first round with 0 Critical and 0 Major, then fix that
round's Minors), the full test suite, clippy and the perf check (`scripts/perf_check.py`).

## Order of work

0. Finish the open branches first: `usages-index` and `merged-manifest-fixes`. Merge them, then start phase 1.
   Phase 1 design notes can be written before that; phase 1 code starts after the merge.

1. Daily coding loop
   - Debugger: attach to the app on a device (JDWP over adb), line breakpoints, step over / into / out,
     variables, watches, the call stack, pause and resume, for Kotlin and Java. Then conditional breakpoints and
     exception breakpoints. Design: [docs/design/debugger.md](design/debugger.md).
   - Format on save (ktfmt or ktlint, with the project's own config).
   - Terminal tab in the bottom panel.
   - Gradle sync view: modules, dependencies and build variants in one panel.
   - Testing agent: the journeys Droid Lite plugin (list, run, watch, failures, proposals, doctor) as a
     first-class item in the Tests tab, documented in the README.

2. Android tools
   - Layout Inspector (the Compose tree and attributes, read from the device).
   - Device Explorer (files on the device, pull and push, `run-as` for the app's own folder).
   - Database Inspector (the app's SQLite and Room databases, read-only first).
   - Network Inspector (the app's requests; the design is checked first).
   - Resource Manager (drawables, colours and strings, with previews).
   - XML layout preview.

3. Build and release
   - APK / AAB Analyzer (apkanalyzer) and Generate signed bundle (bundletool; Droid Lite never stores keys).
   - SDK Manager, and emulator create and edit (sdkmanager, avdmanager).
   - Test coverage (the JaCoCo report in the editor gutter).

4. Deep tools
   - CPU and memory profiler (Perfetto traces).
   - Live preview while typing.
   - Baseline Profile help.

Not planned: an AI assistant panel, App Quality Insights, Firebase panels.

## Rules that stay

- No code from an employer's project is copied into Droid Lite. Checks on a real office project only read it
  through Droid Lite itself.
- Builds go through the Mac's build queue, never during a disk hold.
- Signing keys, tokens and passwords are never stored or logged by Droid Lite.
