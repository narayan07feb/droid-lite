//! Filters for Find usages / references, like Android Studio's scope filter: hide tests, import
//! lines, XML, or any path (`-android-test`, `feature/lending`). Saved with the settings.

use super::FoundLine;
use super::comfort::Settings;
use egui::{RichText, Ui};
use std::path::Path;

/// A test source: a source set under `src/` with "test" in its name (`test`, `androidTest`,
/// `testDebug`, `testFixtures`, `commonTest`, `jvmTest`, `iosTest`), a test-only module
/// (`data-test`, `test-runner`), or a `…Test` / `…Tests` / `…Spec` file.
pub(super) fn is_test(rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    let source_set = parts
        .windows(2)
        .any(|w| w[0] == "src" && w[1].to_ascii_lowercase().contains("test"));
    let module = parts[..parts.len().saturating_sub(1)].iter().any(|p| {
        p.ends_with("-test")
            || p.ends_with("-tests")
            || p.ends_with("-testing")
            || p.starts_with("test-")
    });
    let stem = parts
        .last()
        .and_then(|f| f.rsplit_once('.'))
        .map_or("", |(s, _)| s);
    source_set || module || ["Test", "Tests", "Spec"].iter().any(|s| stem.ends_with(s))
}

/// One row of the Find panel: a group title with its count, or a found line (by index).
#[derive(Debug, PartialEq)]
pub(super) enum Row {
    Group(&'static str, usize),
    Line(usize),
}

/// The rows for the `shown` lines of `found`: when some are tagged read or write (uses of a
/// property or accessor), grouped like Android Studio: writes, then read-and-writes (`+=`,
/// `++`), then reads, then the rest (the declaration, XML); else the lines as they are.
pub(super) fn rows(found: &[FoundLine], shown: &[usize]) -> Vec<Row> {
    use crate::accessors::Access;
    if shown.iter().all(|&i| found[i].access.is_none()) {
        return shown.iter().map(|&i| Row::Line(i)).collect();
    }
    let groups = [
        ("Write", Some(Access::Write)),
        ("Read and write", Some(Access::Both)),
        ("Read", Some(Access::Read)),
        ("Other", None),
    ];
    let mut out = Vec::new();
    for (title, access) in groups {
        let lines: Vec<usize> = shown
            .iter()
            .copied()
            .filter(|&i| found[i].access == access)
            .collect();
        if !lines.is_empty() {
            out.push(Row::Group(title, lines.len()));
            out.extend(lines.into_iter().map(Row::Line));
        }
    }
    out
}

/// Whether a found line passes the filters. `rel` is its path from the project root.
pub(super) fn keep(s: &Settings, rel: &str, f: &FoundLine) -> bool {
    if s.hide_tests && is_test(rel) {
        return false;
    }
    if s.hide_imports && f.text.trim_start().starts_with("import ") {
        return false;
    }
    if s.hide_xml && rel.ends_with(".xml") {
        return false;
    }
    let terms: Vec<&str> = s.usage_path.split_whitespace().collect();
    if terms
        .iter()
        .filter_map(|t| t.strip_prefix('-'))
        .any(|t| !t.is_empty() && rel.contains(t))
    {
        return false;
    }
    let wanted: Vec<&&str> = terms.iter().filter(|t| !t.starts_with('-')).collect();
    wanted.is_empty() || wanted.iter().any(|t| rel.contains(**t))
}

/// The lines of `found` that pass, as indices.
pub(super) fn apply(s: &Settings, root: &Path, found: &[FoundLine]) -> Vec<usize> {
    found
        .iter()
        .enumerate()
        .filter(|(_, f)| {
            let rel = f
                .path
                .strip_prefix(root)
                .unwrap_or(&f.path)
                .to_string_lossy();
            keep(s, &rel, f)
        })
        .map(|(i, _)| i)
        .collect()
}

/// The filter bar. Returns true when a filter changed (the settings are saved then).
pub(super) fn bar(ui: &mut Ui, s: &mut Settings, hidden: usize) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        changed |= ui
            .toggle_value(&mut s.hide_tests, "Hide tests")
            .on_hover_text(
                "test, androidTest, commonTest… source sets, *-test modules, *Test files",
            )
            .changed();
        changed |= ui
            .toggle_value(&mut s.hide_imports, "Hide imports")
            .changed();
        changed |= ui.toggle_value(&mut s.hide_xml, "Hide XML").changed();
        changed |= ui
            .add(
                egui::TextEdit::singleline(&mut s.usage_path)
                    .desired_width(220.0)
                    .hint_text("path: feature/  -android-test"),
            )
            .on_hover_text("Words a path must contain; a word starting with - hides those paths")
            .changed();
        if hidden > 0 {
            ui.label(RichText::new(format!("{hidden} hidden")).color(crate::theme::t().weak));
        }
    });
    if changed {
        s.save();
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_test_sources_in_android_and_kmp_projects() {
        for t in [
            "app/src/test/kotlin/a/LoginViewModelTest.kt",
            "app/src/androidTest/java/a/Flow.kt",
            "app/src/testDebug/kotlin/a/X.kt",
            "core/src/testFixtures/kotlin/a/Fakes.kt",
            "shared/src/commonTest/kotlin/a/X.kt",
            "shared/src/iosTest/kotlin/a/X.kt",
            "feature/card/data-test/src/main/kotlin/a/FakeRepo.kt",
            "android-test/test-runner/src/main/kotlin/a/Runner.kt",
            "app/src/main/kotlin/a/ParserSpec.kt",
        ] {
            assert!(is_test(t), "{t}");
        }
        for t in [
            "app/src/main/kotlin/a/LoginScreen.kt",
            "shared/src/commonMain/kotlin/a/Contest.kt",
            "feature/latest/src/main/kotlin/a/Latest.kt",
            "app/src/main/res/layout/test_mode.xml",
        ] {
            assert!(!is_test(t), "{t}");
        }
    }

    #[test]
    fn filters_tests_imports_xml_and_paths() {
        let line = |text: &str| FoundLine {
            path: "x".into(),
            offset: 0,
            line: 1,
            text: text.into(),
            access: None,
        };
        let mut s = Settings::default();
        let main = "feature/card/src/main/kotlin/a/A.kt";
        let test = "feature/card/src/test/kotlin/a/ATest.kt";
        assert!(keep(&s, test, &line("a()")), "nothing hidden by default");
        s.hide_tests = true;
        assert!(!keep(&s, test, &line("a()")) && keep(&s, main, &line("a()")));
        s.hide_imports = true;
        assert!(!keep(&s, main, &line("import a.b.a")));
        s.hide_xml = true;
        assert!(!keep(&s, "app/src/main/res/layout/a.xml", &line("<a/>")));
        s.usage_path = "-feature/card".into();
        assert!(!keep(&s, main, &line("a()")));
        s.usage_path = "feature/lending".into();
        assert!(!keep(&s, main, &line("a()")));
        assert!(keep(
            &s,
            "feature/lending/src/main/kotlin/B.kt",
            &line("a()")
        ));
    }

    #[test]
    fn tagged_uses_are_grouped_writes_first_and_untagged_lists_stay_flat() {
        use crate::accessors::Access;
        let line = |access| FoundLine {
            path: "x".into(),
            offset: 0,
            line: 1,
            text: String::new(),
            access,
        };
        let plain = [line(None), line(None)];
        assert_eq!(rows(&plain, &[0, 1]), [Row::Line(0), Row::Line(1)]);
        let found = [
            line(Some(Access::Read)),
            line(None),
            line(Some(Access::Write)),
            line(Some(Access::Both)),
            line(Some(Access::Write)),
        ];
        assert_eq!(
            rows(&found, &[0, 1, 2, 3, 4]),
            [
                Row::Group("Write", 2),
                Row::Line(2),
                Row::Line(4),
                Row::Group("Read and write", 1),
                Row::Line(3),
                Row::Group("Read", 1),
                Row::Line(0),
                Row::Group("Other", 1),
                Row::Line(1),
            ]
        );
        // hidden lines are not counted
        assert_eq!(rows(&found, &[0]), [Row::Group("Read", 1), Row::Line(0)]);
    }
}
