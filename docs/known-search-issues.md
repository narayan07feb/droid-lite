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
