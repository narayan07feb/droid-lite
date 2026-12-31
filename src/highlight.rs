//! Syntax colours (Darcula-like) as an egui LayoutJob, with underlines for problems.

use crate::lexer::{Tok, lex};
use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId, Stroke};
use std::ops::Range;

// The signal colours of the theme in use (they differ between dark and light).
pub fn ok() -> Color32 {
    crate::theme::t().ok
}
pub fn warn() -> Color32 {
    crate::theme::t().warn
}
pub fn error() -> Color32 {
    crate::theme::t().error
}
pub fn info() -> Color32 {
    crate::theme::t().info
}

/// `marks` are byte ranges to underline with a colour (lints, diagnostics).
pub fn job(
    text: &str,
    font: FontId,
    marks: &[(Range<usize>, Color32)],
    bg: &[(Range<usize>, Color32)],
) -> LayoutJob {
    let mut job = LayoutJob::default();
    let th = crate::theme::t();
    let plain = TextFormat {
        font_id: font.clone(),
        color: th.code,
        ..Default::default()
    };
    let toks = lex(text);
    // marks by start: each token takes the first mark (in `marks` order) still open over it, in
    // one pass with a heap of open marks by index (a search through every mark per token cost
    // ~100 ms on 5,000 lines); a mark that has ended leaves the heap when it comes to the top
    let mut by_start: Vec<usize> = (0..marks.len()).collect();
    by_start.sort_by_key(|&i| marks[i].0.start);
    let mut next = 0;
    let mut open = std::collections::BinaryHeap::new();
    let mut at = 0;
    for (i, t) in toks.iter().enumerate() {
        if t.range.start > at {
            append(&mut job, text, at..t.range.start, &plain, bg);
        }
        let w = &text[t.range.clone()];
        let next_is_call = toks
            .get(i + 1)
            .is_some_and(|n| &text[n.range.clone()] == "(" || &text[n.range.clone()] == "{");
        let color = match t.kind {
            Tok::Keyword => th.keyword,
            Tok::Str => th.string,
            Tok::Num => th.number,
            Tok::Comment => th.comment,
            Tok::Annotation => th.annotation,
            Tok::Ident if next_is_call => th.call,
            Tok::Ident if w.starts_with(|c: char| c.is_ascii_uppercase()) => th.type_,
            _ => th.code,
        };
        let mut f = TextFormat {
            font_id: font.clone(),
            color,
            italics: t.kind == Tok::Comment,
            ..Default::default()
        };
        while next < by_start.len() && marks[by_start[next]].0.start < t.range.end {
            open.push(std::cmp::Reverse(by_start[next]));
            next += 1;
        }
        // tokens only move forward, so a mark that ended before this one never comes back
        while open.peek().is_some_and(|&std::cmp::Reverse(m)| marks[m].0.end <= t.range.start) {
            open.pop();
        }
        if let Some(&std::cmp::Reverse(m)) = open.peek() {
            f.underline = Stroke::new(1.5, marks[m].1);
        }
        append(&mut job, text, t.range.clone(), &f, bg);
        at = t.range.end;
    }
    if at < text.len() {
        append(&mut job, text, at..text.len(), &plain, bg);
    }
    job.wrap.max_width = f32::INFINITY;
    job
}

/// Appends `text[r]` with format `f`, split where background ranges (find matches, the matching
/// bracket) start and end. Letters on a background take the plain text colour (dark letters on an
/// opaque fill): syntax colours fall under 4.5:1 on these fills.
fn append(
    job: &mut LayoutJob,
    text: &str,
    r: Range<usize>,
    f: &TextFormat,
    bg: &[(Range<usize>, Color32)],
) {
    let mut at = r.start;
    for (b, color) in bg
        .iter()
        .filter(|(b, _)| b.start < r.end && r.start < b.end)
    {
        let (s, e) = (b.start.max(at), b.end.min(r.end));
        if s > at {
            job.append(&text[at..s], 0.0, f.clone());
        }
        if e > s {
            job.append(
                &text[s..e],
                0.0,
                TextFormat {
                    background: *color,
                    // an opaque fill (the current find match) is light amber: dark letters
                    color: if color.is_opaque() {
                        crate::theme::DARK.editor_bg
                    } else {
                        crate::theme::t().text
                    },
                    ..f.clone()
                },
            );
        }
        at = at.max(e);
    }
    if at < r.end {
        job.append(&text[at..r.end], 0.0, f.clone());
    }
}

/// The one changed byte span between `old` and `new`, on char boundaries: `(start, old_end,
/// new_end)`, so `old[start..old_end]` became `new[start..new_end]`.
pub fn edit_span(old: &str, new: &str) -> (usize, usize, usize) {
    let mut start = old
        .bytes()
        .zip(new.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let max_suffix = old.len().min(new.len()) - start;
    let mut suffix = old
        .bytes()
        .rev()
        .zip(new.bytes().rev())
        .take(max_suffix)
        .take_while(|(a, b)| a == b)
        .count();
    while !old.is_char_boundary(start) || !new.is_char_boundary(start) {
        start -= 1;
    }
    while !old.is_char_boundary(old.len() - suffix) || !new.is_char_boundary(new.len() - suffix) {
        suffix -= 1;
    }
    (start, old.len() - suffix, new.len() - suffix)
}

/// Moves a range of the old text over an edit from `edit_span`. `true`: exact, and `patch` draws
/// the same (the edit is before, after or inside the range, or typed at its start, which `patch`
/// gives the word's colour). `false`: the edit covers its start, its end or all of it; the part
/// that survives is kept (empty if none) and the caller must re-colour.
pub fn shift(
    r: &Range<usize>,
    (start, old_end, new_end): (usize, usize, usize),
    old_len: usize,
) -> (Range<usize>, bool) {
    let (a, b) = (r.start, r.end.max(r.start));
    let moved = |x: usize| x - old_end + new_end; // only for x >= old_end
    if b <= start {
        // `patch` grows the last section over text typed at the very end: not this range
        let at_end = b == start && start == old_len && old_end == start && new_end > start;
        (a..b, !at_end)
    } else if a >= old_end && a > start {
        (moved(a)..moved(b), true)
    } else if a <= start && old_end <= b && (old_end == start || old_end - start < b - a) {
        (a..moved(b), true)
    } else {
        let s = if a < start { a } else { new_end };
        let e = if b > old_end { moved(b) } else if a < start { start } else { new_end };
        (s..e.max(s), false)
    }
}

/// Applies one contiguous edit to a coloured job without re-colouring the file: sections before
/// the edit stay, sections after it shift, and the edited span takes the colour of the section it
/// starts in. A full re-colour follows once typing pauses.
pub fn patch(job: &mut LayoutJob, new: &str) {
    use egui::text::ByteIndex as B;
    let (start, old_end, new_end) = edit_span(&job.text, new);
    let mut out: Vec<egui::text::LayoutSection> = Vec::with_capacity(job.sections.len());
    let mut merged: Option<usize> = None; // index in `out` of the section that took the edit
    for mut sec in std::mem::take(&mut job.sections) {
        let (a, b) = (sec.byte_range.start.0, sec.byte_range.end.0);
        if b <= start {
            out.push(sec);
        } else if a >= old_end && a > start {
            sec.byte_range = B(a - old_end + new_end)..B(b - old_end + new_end);
            out.push(sec);
        } else if let Some(i) = merged {
            out[i].byte_range.end = B(out[i].byte_range.end.0.max(if b >= old_end {
                b - old_end + new_end
            } else {
                new_end
            }));
        } else {
            sec.byte_range = B(a.min(start))..B(if b >= old_end {
                b - old_end + new_end
            } else {
                new_end
            });
            out.push(sec);
            merged = Some(out.len() - 1);
        }
    }
    // pure insertion at a section boundary: no section overlapped, so grow the one before it
    if merged.is_none()
        && new_end > start
        && let Some(prev) = out.iter_mut().rev().find(|s| s.byte_range.end.0 == start)
    {
        prev.byte_range.end = B(new_end);
    }
    // make the sections contiguous and cover exactly the new text
    let mut at = 0;
    out.retain_mut(|s| {
        s.byte_range.start = B(at);
        at = at.max(s.byte_range.end.0);
        s.byte_range.start.0 < s.byte_range.end.0
    });
    match out.last_mut() {
        Some(last) => last.byte_range.end = B(new.len()),
        None if !new.is_empty() => out.push(egui::text::LayoutSection {
            leading_space: 0.0,
            byte_range: B(0)..B(new.len()),
            format: job
                .sections
                .first()
                .map(|s| s.format.clone())
                .unwrap_or_default(),
        }),
        None => {}
    }
    job.sections = out;
    job.text = new.to_string();
}

#[cfg(test)]
mod mark_tests {
    use egui::{Color32, FontId, Stroke};
    use std::ops::Range;

    /// The search `job` used before (each token looks through every mark), kept to check against.
    fn old_underline(marks: &[(Range<usize>, Color32)], t: &Range<usize>) -> Stroke {
        marks
            .iter()
            .find(|(r, _)| r.start < t.end && t.start < r.end)
            .map_or(Stroke::NONE, |(_, c)| Stroke::new(1.5, *c))
    }

    /// Each byte's underline is the one the old search gives its token (none between tokens);
    /// sections with the same format merge, so this is checked byte by byte over the whole text.
    fn same_as_old(text: &str, marks: &[(Range<usize>, Color32)], bg: &[(Range<usize>, Color32)]) {
        let toks = crate::lexer::lex(text);
        let job = super::job(text, FontId::monospace(13.0), marks, bg);
        assert_eq!(job.text, text);
        let mut at = 0;
        for sec in &job.sections {
            let r = sec.byte_range.start.0..sec.byte_range.end.0;
            assert_eq!(r.start, at, "the sections cover the text without a gap");
            at = r.end;
            for b in r.clone() {
                let want = toks
                    .iter()
                    .find(|t| t.range.contains(&b))
                    .map_or(Stroke::NONE, |t| old_underline(marks, &t.range));
                assert_eq!(sec.format.underline, want, "byte {b} in {r:?} {:?} marks {marks:?} bg {bg:?}", &text[r.clone()]);
            }
        }
        assert_eq!(at, text.len(), "the sections reach the end");
    }

    #[test]
    fn nested_overlapping_and_shared_marks_underline_as_before() {
        let text = "fun a(x: Int) {\n    val count = compute(x, \"label\") // note\n}\n";
        let (red, blue, green) = (Color32::RED, Color32::BLUE, Color32::GREEN);
        // a problem inside a problem, either order
        same_as_old(text, &[(4..40, red), (20..25, blue)], &[]);
        same_as_old(text, &[(20..25, blue), (4..40, red)], &[]);
        // two problems at one place, an empty one, one past the end, a reversed one
        same_as_old(text, &[(20..25, blue), (20..25, green), (30..30, red), (60..90, red)], &[]);
        #[allow(clippy::reversed_empty_ranges)]
        let reversed = 23..22;
        same_as_old(text, &[(reversed, red)], &[]);
        // many marks open over the same tokens
        let wide: Vec<(Range<usize>, Color32)> = (0..500).map(|_| (0..text.len(), green)).collect();
        same_as_old(text, &wide, &[]);
        // a find match inside a problem splits the token, the underline stays
        same_as_old(text, &[(16..40, red)], &[(21..24, Color32::YELLOW)]);

        // random marks and matches against the old search
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..2000 {
            let mut marks: Vec<(Range<usize>, Color32)> = Vec::new();
            for i in 0..next(10) {
                let c = Color32::from_rgb(i as u8 * 20, 7, 9);
                let r = match (next(5), marks.last()) {
                    (0, Some((p, _))) => p.clone(), // the same place as the one before
                    (1, Some((p, _))) if p.start <= p.end => {
                        let a = p.start + next(p.len() + 1);
                        a..a + next(p.end - a + 1) // inside the one before
                    }
                    (2, _) => {
                        let a = next(text.len() + 4);
                        a..a.saturating_sub(next(4)) // reversed (start after end)
                    }
                    _ => {
                        let a = next(text.len() + 4);
                        a..a + next(16)
                    }
                };
                marks.push((r, c));
            }
            let bg: Vec<(Range<usize>, Color32)> = (0..next(3))
                .map(|_| {
                    let a = next(text.len());
                    (a..(a + 1 + next(8)).min(text.len()), Color32::YELLOW)
                })
                .collect();
            same_as_old(text, &marks, &bg);
        }
    }
}

#[cfg(test)]
mod bg_tests {
    #[test]
    fn background_ranges_split_tokens() {
        let bg = [(4..9, egui::Color32::RED)];
        let job = super::job("val count = 1", egui::FontId::monospace(13.0), &[], &bg);
        let painted: String = job
            .sections
            .iter()
            .filter(|s| s.format.background == egui::Color32::RED)
            .map(|s| &job.text[s.byte_range.start.0..s.byte_range.end.0])
            .collect();
        assert_eq!(painted, "count");
        // letters on a match: dark on an opaque fill, plain text on a see-through one (syntax
        // colours are under 4.5:1 there)
        let colour = |job: &egui::text::LayoutJob, bg: egui::Color32| {
            let on: Vec<_> = job.sections.iter().filter(|s| s.format.background == bg).collect();
            assert!(!on.is_empty());
            on.iter().map(|s| s.format.color).collect::<std::collections::HashSet<_>>()
        };
        assert_eq!(colour(&job, egui::Color32::RED), [crate::theme::DARK.editor_bg].into());
        let see = egui::Color32::from_rgba_unmultiplied(0xE0, 0xA0, 0x30, 50);
        let job = super::job("val count = 1", egui::FontId::monospace(13.0), &[], &[(4..9, see)]);
        assert_eq!(colour(&job, see), [crate::theme::t().text].into());
    }
}

#[cfg(test)]
mod shift_tests {
    use super::*;

    /// "bb" of "aa bb cc" (3..5) after each edit; `true` where `patch` draws the same.
    #[test]
    fn a_range_moves_like_its_section() {
        for (new, want, exact) in [
            ("zaa bb cc", 4..6, true),  // before it
            ("aa bxb cc", 3..6, true),  // inside: it grows
            ("aa xbb cc", 3..6, true),  // typed at its start: the word takes it
            ("aa bbx cc", 3..5, true),  // typed at its end: the next section takes it
            ("aa bb ccz", 3..5, true),  // after it
            ("aa b cc", 3..4, true),    // a part of it deleted
            ("ab cc", 1..2, false),     // its start deleted: the surviving "b"
            ("aa b", 3..4, false),      // its end deleted with what follows
            ("aa  cc", 3..3, false),    // all of it deleted: empty, kept
            ("a", 1..1, false),         // all after the first byte deleted
            ("zz", 2..2, false),        // the whole text replaced
        ] {
            let span = edit_span("aa bb cc", new);
            assert_eq!(shift(&(3..5), span, 8), (want, exact), "{new}");
        }
        // typed at the very end after it: `patch` grows its section, so re-colour
        assert_eq!(shift(&(3..5), edit_span("aa bb", "aa bbx"), 5), (3..5, false));
    }
}

#[cfg(test)]
mod patch_tests {
    fn check(old: &str, new: &str) {
        let font = egui::FontId::monospace(13.0);
        let mut job = super::job(old, font, &[], &[]);
        super::patch(&mut job, new);
        assert_eq!(job.text, new);
        let mut at = 0;
        for s in &job.sections {
            assert_eq!(
                s.byte_range.start.0,
                at,
                "gap or overlap in {:?} for {old:?} -> {new:?}",
                job.sections
                    .iter()
                    .map(|s| s.byte_range.start.0..s.byte_range.end.0)
                    .collect::<Vec<_>>()
            );
            assert!(s.byte_range.end.0 > s.byte_range.start.0);
            at = s.byte_range.end.0;
        }
        assert_eq!(at, new.len(), "{old:?} -> {new:?}");
    }

    #[test]
    fn patched_sections_stay_contiguous() {
        let base = "fun a() {\n    val x = \"hé\" // c\n}\n";
        check(base, &base.replace("val", "vall"));
        check(base, &base.replace("val ", ""));
        check(base, &format!("{base}x"));
        check(base, &format!("x{base}"));
        check(base, &base.replace("hé", "hé😀"));
        check(base, "");
        check("", "abc");
        check(base, &base.replace("// c", ""));
    }
}

#[cfg(test)]
mod perf {
    /// Times one keystroke in a 10 000-line file: full colouring vs the typing patch.
    /// `cargo test --release large_file -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn large_file_keystroke_time() {
        let line =
            "    val state = remember { mutableStateOf(listOf(1, 2, 3)) } // comment \"x\"\n";
        let text: String = (0..10_000)
            .map(|i| {
                if i % 50 == 0 {
                    format!("fun f{i}() {{\n")
                } else {
                    line.to_string()
                }
            })
            .collect();
        let font = egui::FontId::monospace(13.0);
        let mut job = super::job(&text, font.clone(), &[], &[]);
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let mut t = text.clone();
            for round in 0..3 {
                t.insert(t.len() / 2, 'x');
                let a = std::time::Instant::now();
                let _full = super::job(&t, font.clone(), &[], &[]);
                let b = std::time::Instant::now();
                super::patch(&mut job, &t);
                let c = std::time::Instant::now();
                let g = ui.fonts_mut(|f| f.layout_job(job.clone()));
                let d = std::time::Instant::now();
                println!("round {round}: full colour {:.1} ms, patch {:.2} ms, layout {:.1} ms ({} rows)", (b - a).as_secs_f64() * 1e3, (c - b).as_secs_f64() * 1e3, (d - c).as_secs_f64() * 1e3, g.rows.len());
            }
        });
    }
}
