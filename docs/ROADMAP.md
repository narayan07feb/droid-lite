# Droid Lite roadmap

Agreed 23 Nov 2026; since 13 Dec only [one part](#now-the-right-place-every-time) is worked on. Goal: Droid Lite
has the Android Studio tools used in a normal working week. It does not aim for full Android Studio parity.

- Who it is for first: daily Android work on a large office project, then the ForgeByte games.
- Scope: the tools opened in a normal week. Tools nobody opens weekly are left out.
- Reuse engines that already exist (kotlin-lsp, JDWP, adb, Perfetto, apkanalyzer, bundletool, ktfmt). Do not
  rewrite them.

Every phase ends with a fresh-reviewer loop (stop at the first round with 0 Critical and 0 Major, then fix that
round's Minors), the full test suite, clippy and the perf check (`scripts/perf_check.py`).

## Now: the right place, every time

Decided 13 Dec 2026: Droid Lite does not need every Android Studio tool. Finding usages, going to the right file
and line, and searching must give the same results as Android Studio. Only this is worked on:

- Find usages.
- Go to declaration (the right file and the right line).
- Search: everywhere, open type, open file, find in files.

How: measure first, with JetBrains' kotlin-lsp in place of Android Studio, on real projects (the lists stay outside
this repository). Fix the biggest group of misses first, one small pull request each, with the numbers before and
after.
Target: 99 % the same answers for each feature, and the perf check does not get worse.

## Open small items

- Later (2 Jan 2027): Go to lists with Android Studio's match degree (`MinusculeMatcher`: word starts, case,
  fragments, skipped humps, a match to the end of the name) in place of the fuzzy matcher's score. On an equal
  degree Android Studio orders by name (A-Z; Go to File: the name without the extension, then fewer folders),
  but Droid Lite puts the shorter name first. 3 measured rows need it: a camel-hump query (`SFT`: SendFeedbackTest
  before SetupFoldTest), a prefix (`Sto`: Stock before Stop), a file (`ind`: `index.html` before a deeper
  `index.ts`). The short way (only take the name length out of the score) was measured and is NOT the fix: over
  about 1,600 search rows it gained 5 and lost 15, because the length also hid the fuzzy score's gap penalty.
- Later (2 Jan 2027): when Find usages lists only the declaration of an object expression's member, the panel says
  in one short line that calls through the interface are not listed, so that a list with one place does not read
  as "unused".

(The whole-text compare of a tab with problem underlines at rest was measured on 31 Dec 2026: no gain in the
frame time, so it stays as it is.)

## Parked until the owner asks

All the work in the list below that is not done yet, the terminal tab too (its pull request stays a draft). When
this work starts again, it goes in this order.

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
