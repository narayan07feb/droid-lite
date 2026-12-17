# Known search issues

Faults in name search that the earlier search had too. Each one has a repro. They come from the review of the letter case change (PR #19) and were found by reading nucleo-matcher 0.3.1, not by a run.

## 1. A `'` word in lowercase with a digit first misses a name

- Repro: Go to Class, query `'12a`, a name `x12A` (or `x12a`). Expected: found. Actual: not found.
- Cause: nucleo 0.3.1 `exact.rs` `substring_match_ascii`, the `Some(len)` case: when the first lowercase letter of the needle is at index 2 or later, it searches the lowercase needle with case (`memmem`) in a haystack cut short by that index.
- The same query with a capital (`'12A`) finds the name: a query with nucleo syntax and a capital keeps the old case rule.

## 2. A final sigma in a name trips a nucleo debug check

- Repro: query `σé`, a name `ςσé`, in a debug build. Expected: found. Actual: a `debug_assert` in `fuzzy_optimal.rs` fails (release builds go on).
- Cause: `Char::normalize` folds a lowercase `ς` to `σ` (prefilter), `char_class_and_normalize` does not when normalization is off (the `é` turns it off).

## 3. Letters with combining marks do not find the same name

- Repro: a query of letters that each have a combining accent (`a` + U+0301, again and again), and a name that is the same text. Expected: found. Actual: not found.
- Cause: nucleo keeps the needle as Unicode (the raw query is not ASCII), but `Utf32Str::new` gives an ASCII haystack when each grapheme starts with ASCII.

## 4. A query of very many words is slow on a very long name

- Repro: a query of many one-letter words (`a a a ...`, up to the 1000 character cut, about 500 words) on a name of millions of `b` letters with `a` only late in it. Each word scans the whole name.
- Low priority: real names are short.

## 5. A `'` word misses a match at the very end of a non-ASCII name

- Repro: query `'Foo`, a name `éFoo`. Expected: found. Actual: not found.
- Cause: nucleo 0.3.1 `exact.rs` `substring_match_non_ascii` tries start positions `start..end`, so the last possible start is never tried.

## 6. A `^` or `$` word with a capital misses a longer name

- Repro: query `^Foo` on a name `FooBar`, or `Foo$` on `MyFoo`. Expected: found. Actual: not found. The same words in lowercase (`^foo`, `foo$`) find them.
- Cause: nucleo 0.3.1 `lib.rs` `exact_match_impl`: with case respected, it compares the whole name with the word (`haystack == needle`), not the part from `start` to `end`.

## 7. A capital query with other punctuation, or of 100 or more characters, keeps the case of each letter

- Repro: query `C++` (or `C++*`) on a name `c++.kt`. Expected (Android Studio): found. Actual: not found. Also a query of 100 or more characters with a capital, with or without `*`.
- Cause: the Go to letter-case rule ignores case only for one word of letters, digits and `_ . -` under 100 characters; other queries with a capital use nucleo's smart case, as before that rule.
- Android Studio past 100 characters matches the letters in order as one piece and skips spaces in the name (`MinusculeMatcherImpl.matchBySubstring`), so it can find a name with fewer letters than the query (`new` + 96 `*` + `filex` on `New File`). Droid Lite does not copy that.

## 8. A capital query with a `*` inside keeps the case of each letter

- Repro: query `Main*xml` on a name `main_activity.xml`, or `A*.html` on `after.html`. Expected (Android Studio): found. Actual: not found. `Main` alone finds `main_activity.xml`.
- Cause, by design (project lead's call on the `*` change): a `*` inside works as a space, and a query with a capital and a space keeps nucleo's smart case. It also keeps Android Studio's rule that a capital after a `*` starts a word: `*get*A` does not find `getClass`.

## 9. Go to: keys in one frame and Android Studio's search delay

Droid Lite runs one search of a Go to window per frame. Android Studio takes the keys one by one and searches 100 ms after the last change. So some fast key sequences give a different "include non-project items" state than Android Studio. Master has the same kind of difference for other keys (Enter before the frame's typing, two shortcuts in one frame run in binding order).

Found by review rounds 6 to 9 of the "project items first" change. Each case needs two or more input events in one frame (about 16 ms), or a press before the 100 ms search ends.

### Cases (fixture of the e2e test `e2e_go_to_lists_library_items_only_when_the_project_has_none_or_on_a_second_press`)

1. Class `ModifierX` (on by itself), then in one frame: the Class shortcut, then Backspace. Android Studio: off by hand. Droid Lite: the edit is searched first, then the press: on.
2. Class open, then in one frame: the Class shortcut, then the Symbol shortcut. The shortcuts run in binding order. A press that waits is lost at the switch.
3. Symbol `CoreBu` (on by itself), then in one frame: Backspace, the Symbol shortcut, text `ut`. Android Studio: on by hand. Droid Lite: all edits first, then the press: off.
4. Class `ModifierX` (on by itself), then in one frame: Backspace, the Class shortcut, the Symbol shortcut. Back in Class, Android Studio has it on; Droid Lite may not.
5. Symbol `Z` (on by itself), then in one frame: Backspace, `Z`, the Symbol shortcut. Android Studio sees the empty text and turns it off before the press turns it on. Droid Lite sees only the final `Z`.
6. Symbol, type `CoreBu` and press the Symbol shortcut within 100 ms. Android Studio: the press comes before the delayed search, so it turns it on by hand. Droid Lite: the search runs first (on by itself), then the press turns it off.
7. Symbol `CoreBu` (on), select all, then in one frame: Backspace and a paste of `/CoreBu`. Android Studio sees the empty text (off), then a command only. Droid Lite sees `/CoreBu`, which contains `CoreBu`: stays on.

### What a fix needs

Process the input events of a frame one at a time for the search window (each edit, then a search, then the next key), and model the 100 ms delay of the search. A tried fix (move the events after a Go to press to the next frame) changed the input of every window and kept making new cases, so it was removed.

## 10. Go to: items of one name do not use the module's dependencies

Android Studio puts an item in the current module's resolve scope before one outside it
(`InResolveScopeWeigher`). Droid Lite has no dependency graph for each module, so every item
counts as in scope. Two same-name items, one in a module the current module does not depend on,
can come in the other order.

## 11. Go to: a qualified query does not keep the items of one name together

Android Studio scores a short name once and orders the items of that name by their package
inside the group (`processByNames`). Droid Lite scores each item of a qualified query (`ui.Main`)
with its package, so two `Main` classes in other packages can be apart in the list, with a
different name between them.
The qualifier's gap and length also come before the nearer-first order: with `a/W.kt`
(`package a.ui`) and an open `longer/W.kt` (`package longer.ui`), the query `ui.Widget` lists
`a.ui.Widget` first, where Android Studio lists the open file's `longer.ui.Widget` first (proximity
right after an exact match, `DefaultChooseByNameItemProvider`). Master does the same. (Traced in
the code, not run.)

## 12. Go to: items of one name do not use the query's match on the qualified name

Inside one name, after the nearer first, Android Studio orders by the match of `*` + the query
on the qualified name (`MatchResult.compareTo`: its degree, then the name without case). The
degree takes IntelliJ's first match from the left, so a package or outer class that holds the
query (`a.Widgets.Widget` for `Widget`) loses the point for a match at the end, and a class with
no package gets the point for a match at the start. Droid Lite orders by the qualified name
without case only. A port needs IntelliJ's own matcher (`MinusculeMatcherImpl`) for the
qualified name.

## 13. Go to: source sets come from names, not from Gradle

Android Studio weighs an item by the kind of its source root (`DirectoryTypeWeigher`: sources,
test sources, resources) and by the root itself (`SameSourceRootWeigher`), from the source sets
Gradle registers. Droid Lite has no model of the source sets. This rule is the specification:

- `src/<set>/<java|kotlin|resources>` right in a module's folder is a source root when `<set>` is
  `main`, `debug` or `release`; `test`, `androidTest` or `testFixtures`, alone or followed by
  `Debug` or `Release`; or when the whole set name is in the module's build file text (`build.gradle.kts`,
  else `build.gradle`), in any case.
- The kind: `resources` is resources; a set that starts with `test` or `androidTest`, or ends in
  `Test`, is test sources; any other is sources.

So a flavor's set (`freeDebug`) counts only when the build file names it, a word in a comment of
the build file counts, and a flavor named `internalTest` is test sources.

## 14. Go to: the qualified name has only the innermost class

Inside one name, Android Studio orders by the full qualified name, with every outer class
(`p.A.Z.Widget`). The scanner keeps only the class right around a declaration (`Decl.container`),
so Droid Lite orders by `p.Z.Widget`. Repro: `package p` with `class A { class Z { class Widget } }`
in one file and `class B { class Y { class Widget } }` in another. Android Studio lists
`p.A.Z.Widget` first; Droid Lite lists `p.B.Y.Widget` first (`Y` before `Z`). A fix records every
outer class in the scanner, from its brace stack; a guess from the names in the file fails on a
class name used twice.

## 15. Go to: a query of only `*` lists the first files by path

A query of only stars (`*`, `**`) is empty once the stars are dropped, so `rank` takes the first
items in path order with no score and no order of its own (`rank`'s empty-query return). Android
Studio orders those items as any other equal-score items (by name, then nearer first). Repro: two
`Widget` classes in `z/W.kt` (open) and `a/W.kt`; the query `*` lists `a/W.kt` first. Master does
the same. (Traced in the code: `*` with the leading stars dropped is empty; not run.)

## 16. Go to: an escaped Kotlin class name keeps its backticks

The Kotlin scanner stores a class name as its token text, so `` class `Zoo Card` `` is stored with
the backticks (`src/kotlin.rs`, the `class` arm). The query matches and scores the name with them:
a match at the name's start is one letter in, and a query with a space or other text inside the
backticks matches the stored text, not the name Android Studio shows. The order inside one name
drops the backticks (`same_name_order`). Master does the same. (Traced in the code, not run.)

## 17. Go to declaration: a member of a value from an unqualified library call

A chain starts only from a call with a receiver (`factory.make().open()`) or a full package name
(`demo.lib.makeAddress().open()`). An unqualified call of an imported library function
(`import demo.lib.makeAddress`, then `makeAddress().open()` or `val a = makeAddress()` and
`a.open()`) keeps the resolver's earlier answer, which finds no declaration when the project has no
`open`. An earlier review round made this fall back on purpose (the test
`e2e_r10_unqualified_origin_and_property_receiver_keep_the_earlier_answer`). Android Studio opens
`Address.open()`. Master does the same as this branch (no declaration found).
