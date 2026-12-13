//! Format on save with the project's own ktlint: which version it names, its jar from Maven Central,
//! and one run over one file's text. No Gradle run.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(30);

/// What the project's build files say about ktlint.
#[derive(Debug, PartialEq)]
struct Setup {
    version: String,
    /// ktlint runs through Spotless, which uses the `intellij_idea` style when `.editorconfig` names none.
    spotless: bool,
}

/// The text formatted, `None` when the project does not use ktlint. `path` is absolute: ktlint reads no
/// `.editorconfig` for a relative path. `status` gets a line while the jar downloads.
pub fn run(
    root: &Path,
    path: &Path,
    text: &str,
    status: &dyn Fn(String),
) -> Result<Option<String>, String> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    let Some(setup) = setup(&build_files(root))? else {
        return Ok(None);
    };
    let dir = crate::preview::dir();
    let mut cmd = match std::env::var_os("DROID_LITE_KTLINT") {
        Some(c) => Command::new(c), // tests: a stand-in
        None => {
            let jar =
                crate::preview_base::ktlint(&setup.version, &dir.join("m2"), &|s, _| status(s))?;
            let mut c = Command::new(crate::preview::java());
            // an app opened from Finder has no locale: Java would write "?" for every "é"
            c.args([
                "-Dfile.encoding=UTF-8",
                "-Dstdout.encoding=UTF-8",
                "-Dsun.stdout.encoding=UTF-8",
            ])
            .arg("-jar")
            .arg(jar);
            c
        }
    };
    cmd.args(["--stdin", "--format", "--log-level=none"])
        .arg(format!("--stdin-path={}", path.display()))
        .current_dir(root);
    if setup.spotless {
        // ktlint's default file: used only for what the project's own files do not set
        let style = dir.join("ktlint-spotless.editorconfig");
        let want = "[*.{kt,kts}]\nktlint_code_style = intellij_idea\n";
        // written once: another window's ktlint may be reading it
        if !std::fs::read(&style).is_ok_and(|b| b == want.as_bytes()) {
            std::fs::create_dir_all(&dir)
                .and_then(|_| std::fs::write(&style, want))
                .map_err(|e| format!("{}: {e}", style.display()))?;
        }
        cmd.arg(format!("--editorconfig={}", style.display()));
    }
    let out = crate::capture::output_of(&mut cmd, text, LIMIT)
        .map_err(|e| format!("ktlint did not run: {e}"))?;
    answer(text, out).map(Some)
}

/// ktlint's answer, checked. Its exit code does not say whether the text is good: a file it cannot read
/// gives 0 and no text, a rule it cannot fix gives 1 and good text.
fn answer(text: &str, out: std::process::Output) -> Result<String, String> {
    let err = String::from_utf8_lossy(&out.stderr);
    let new = String::from_utf8(out.stdout).map_err(|_| "its answer is not UTF-8".to_string())?;
    if !matches!(out.status.code(), Some(0 | 1))
        || new.trim().is_empty()
        || err.contains("Not a valid Kotlin file")
    {
        let why = err.lines().find(|l| !l.trim().is_empty());
        return Err(why.unwrap_or("it gave no text").trim().to_string());
    }
    // ktlint can turn Windows line ends into \n
    if text.contains("\r\n") && !new.contains("\r\n") {
        return Ok(new.replace('\n', "\r\n"));
    }
    Ok(new)
}

/// The version catalog, the Gradle scripts, and the Kotlin of `buildSrc` and `build-logic`.
fn build_files(root: &Path) -> Vec<String> {
    ignore::WalkBuilder::new(root)
        .build()
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy();
            name.ends_with(".gradle")
                || name.ends_with(".gradle.kts")
                || name == "libs.versions.toml"
                || name.ends_with(".kt")
                    && e.path()
                        .strip_prefix(root)
                        .is_ok_and(|p| p.starts_with("buildSrc") || p.starts_with("build-logic"))
        })
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .collect()
}

/// The one ktlint version `files` name: `ktlint("1.4.0")` (Spotless), the version in a `ktlint { }` block (the
/// ktlint Gradle plugin), or a catalog version with ktlint in its name. `None`: no ktlint here.
fn setup(files: &[String]) -> Result<Option<Setup>, String> {
    let mut named = BTreeSet::new();
    let (mut uses, mut spotless) = (false, false);
    for file in files {
        let mut block = 0; // brace depth inside `ktlint { }`
        for line in file.lines().map(str::trim) {
            if line.starts_with("//") || line.starts_with('#') || line.starts_with('*') {
                continue;
            }
            spotless |= line.contains("com.diffplug.spotless");
            let at = line.to_lowercase().find("ktlint");
            uses |= at.is_some();
            let opens = at.is_some() && line.ends_with('{');
            if at.is_some() || block > 0 && line.starts_with("version") {
                // ktlint("1.4.0"), ktlint = "1.4.0", version.set("1.4.0")
                named.extend(
                    line.split(['"', '\''])
                        .skip(1)
                        .step_by(2)
                        .filter(|s| is_version(s)),
                );
            }
            if opens || block > 0 {
                block += line.matches('{').count();
                block = block.saturating_sub(line.matches('}').count());
            }
        }
    }
    if !uses {
        return Ok(None);
    }
    // the ktlint Gradle plugin's own version (12.1.0) is named the same way: not in the list
    let known: Vec<_> = named
        .iter()
        .filter(|v| crate::preview_base::knows_ktlint(v))
        .collect();
    match known[..] {
        [v] => Ok(Some(Setup {
            version: v.to_string(),
            spotless,
        })),
        [] if named.is_empty() => Err("the build files name no ktlint version".into()),
        [] => Err(format!(
            "the build files name no ktlint version from 1.4.0 to 1.8.0 (found {})",
            named.into_iter().collect::<Vec<_>>().join(", ")
        )),
        _ => Err("the build files name more than one ktlint version".into()),
    }
}

fn is_version(s: &str) -> bool {
    s.split('.').count() == 3 && s.split('.').all(|p| p.parse::<u32>().is_ok())
}

/// Where the cursor goes: the same place in the same line (blanks and a last comma aside, so removed imports
/// above do not move it), else after as many non-blank characters as before.
pub fn cursor(old: &str, at: usize, new: &str) -> usize {
    let at = old.floor_char_boundary(at);
    let blank = |s: &str| s.chars().filter(|c| !c.is_whitespace()).count();
    // the end of the `n`th non-blank character of `s`
    let after = |s: &str, n: usize| match n {
        0 => 0,
        _ => s
            .char_indices()
            .filter(|(_, c)| !c.is_whitespace())
            .nth(n - 1)
            .map_or(s.len(), |(i, c)| i + c.len_utf8()),
    };
    let key = |l: &str| {
        l.split_whitespace()
            .collect::<String>()
            .trim_end_matches(',')
            .to_string()
    };
    let start = old[..at].rfind('\n').map_or(0, |i| i + 1);
    let mine = key(old[start..].lines().next().unwrap_or(""));
    if mine.is_empty() {
        // an empty line: the one after the last line with text, if there still is one
        let text = old[..start].trim_end().len();
        if text == 0 {
            return 0;
        }
        let end = cursor(old, text, new);
        let line = new[end..].find('\n').map_or(new.len(), |i| end + i + 1);
        let next = new[line..].lines().next();
        return if next.is_none_or(|l| l.trim().is_empty()) {
            line
        } else {
            end
        };
    }
    let before = blank(&old[start..at]);
    let nth = old[..start].lines().filter(|l| key(l) == mine).count();
    let mut from = 0;
    let mut same = new.split_inclusive('\n').filter_map(|l| {
        let line = (from, l);
        from += l.len();
        (key(l) == mine).then_some(line)
    });
    match same.nth(nth) {
        // in the indentation: before the first character
        Some((from, l)) if before == 0 && at > start => from + l.len() - l.trim_start().len(),
        Some((from, l)) => from + after(l.trim_end(), before),
        None => after(new, blank(&old[..at])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(files: &[&str]) -> Result<Option<Setup>, String> {
        setup(&files.iter().map(|f| f.to_string()).collect::<Vec<_>>())
    }

    fn is(version: &str, spotless: bool) -> Result<Option<Setup>, String> {
        Ok(Some(Setup {
            version: version.into(),
            spotless,
        }))
    }

    #[test]
    fn the_ktlint_version_comes_from_the_catalog_spotless_or_the_ktlint_plugin() {
        let toml = "[versions]\nktlint = \"1.4.0\"\n[plugins]\nspotless = { id = \"com.diffplug.spotless\", version = \"8.3.0\" }\n";
        assert_eq!(
            of(&[toml, "ktlint(libs.versions.ktlint.get())"]),
            is("1.4.0", true)
        );
        let spotless = "plugins { id(\"com.diffplug.spotless\") version \"8.3.0\" }\nspotless {\n  kotlin {\n    ktlint(\"1.5.0\")\n  }\n}\n";
        assert_eq!(of(&[spotless]), is("1.5.0", true));
        let plugin = "plugins {\n  id(\"org.jlleitschuh.gradle.ktlint\") version \"12.1.0\"\n}\nktlint {\n  android.set(true)\n  version.set(\"1.8.0\")\n}\nandroid { version = \"1.0.0\" }\n";
        assert_eq!(of(&[plugin]), is("1.8.0", false));
    }

    #[test]
    fn a_project_without_one_known_ktlint_version_is_not_formatted() {
        assert_eq!(
            of(&["plugins { id(\"com.android.application\") version \"9.2.1\" }"]),
            Ok(None)
        );
        assert_eq!(of(&["// ktlint(\"1.4.0\")"]), Ok(None));
        assert!(
            of(&["ktlint()"])
                .unwrap_err()
                .contains("name no ktlint version")
        );
        assert!(of(&["ktlint(\"1.3.1\")"]).unwrap_err().contains("1.3.1"));
        assert!(
            of(&["ktlint(\"1.4.0\")", "ktlint(\"1.5.0\")"])
                .unwrap_err()
                .contains("more than one")
        );
    }

    #[test]
    fn an_empty_or_broken_answer_is_never_the_files_text() {
        use std::os::unix::process::ExitStatusExt;
        let out = |code: i32, text: &str, err: &str| {
            answer(
                "fun f() = 1\r\n",
                std::process::Output {
                    status: std::process::ExitStatus::from_raw(code),
                    stdout: text.into(),
                    stderr: err.into(),
                },
            )
        };
        assert!(out(0, "", "<stdin>:1:7: Not a valid Kotlin file").is_err());
        assert!(out(0, "\n", "").is_err());
        assert!(out(0, "fun", "<stdin>:1:7: Not a valid Kotlin file").is_err());
        assert!(out(9, "fun", "").is_err(), "killed by a signal");
        assert!(
            out(2 << 8, "fun", "").is_err(),
            "an exit code ktlint does not use for an answer"
        );
        // a rule it cannot fix: exit 1 with good text; Windows line ends stay
        assert_eq!(
            out(1 << 8, "fun g() = 1\n", "Wildcard import").unwrap(),
            "fun g() = 1\r\n"
        );
        assert_eq!(out(0, "fun g() = 1\r\n", "").unwrap(), "fun g() = 1\r\n");
    }

    /// The real ktlint, downloaded, on a project its own formatter accepts: no file may change, and text that
    /// is not ASCII survives. `DROID_LITE_KTLINT_PROJECT=<folder> cargo test real_ktlint -- --ignored`
    #[test]
    #[ignore = "downloads ktlint and needs a project"]
    fn real_ktlint_leaves_a_formatted_project_as_it_is() {
        let root = std::path::PathBuf::from(std::env::var("DROID_LITE_KTLINT_PROJECT").unwrap());
        let files: Vec<_> = ignore::WalkBuilder::new(&root)
            .sort_by_file_path(|a, b| a.cmp(b))
            .build()
            .flatten()
            .map(|e| e.into_path())
            .filter(|p| {
                p.extension().is_some_and(|e| e == "kt")
                    && p.components().any(|c| c.as_os_str() == "src")
            })
            .step_by(15)
            .collect();
        assert!(!files.is_empty());
        for f in &files {
            let text = std::fs::read_to_string(f).unwrap();
            let start = std::time::Instant::now();
            let new = run(&root, f, &text, &|s| println!("{s}")).unwrap().unwrap();
            println!("{:?} {}", start.elapsed(), f.display());
            assert!(new == text, "{} changed", f.display());
        }
        let new = run(
            &root,
            &files[0],
            "package a\n\nval  s = \"é ₹ 🎉\"\n",
            &|_| {},
        )
        .unwrap();
        assert_eq!(new.unwrap(), "package a\n\nval s = \"é ₹ 🎉\"\n");
    }

    #[test]
    fn the_cursor_stays_in_its_line_when_lines_above_go() {
        let old = "import a.Unused\nimport b.B\n\nfun f() {\n  g(\n    1,\n    x\n  )\n  g(\n    x\n  )\n}\n";
        let new = "import b.B\n\nfun f() {\n    g(\n        1,\n        x,\n    )\n    g(\n        x,\n    )\n}\n";
        let at = old.rfind('x').unwrap();
        assert_eq!(cursor(old, at + 1, new), new.rfind('x').unwrap() + 1);
        assert_eq!(
            cursor(old, at - 1, new),
            new.rfind('x').unwrap(),
            "in the indentation"
        );
        // Enter, then save: the empty line, or the end of the line before when ktlint removed it
        let typed = old.replace("fun f() {\n", "fun f() {\n  \n");
        let at = typed.find("{\n").unwrap() + 4;
        let kept = new.replace("fun f() {\n", "fun f() {\n\n");
        assert_eq!(cursor(&typed, at, &kept), kept.find("{\n").unwrap() + 2);
        assert_eq!(cursor(&typed, at, new), new.find("{\n").unwrap() + 1);
        assert_eq!(cursor("\n\na\n", 1, "a\n"), 0);
        assert_eq!(cursor("a\n", 2, "a\n"), 2, "the empty last line");
        assert_eq!(cursor("a\n\n", 3, "a"), 1);
    }

    #[test]
    fn the_cursor_stays_on_its_word() {
        let (old, new) = ("fun  f( é:Int )=é+1", "fun f(é: Int) = é + 1\n");
        let at = old.rfind("é").unwrap();
        assert_eq!(&new[..cursor(old, at + 2, new)], "fun f(é: Int) = é");
        assert_eq!(cursor(old, 0, new), 0);
        assert_eq!(cursor("ab", 2, "a"), 1, "never past the end");
        assert_eq!(cursor("a", 9, "a"), 1, "a cursor from a longer text");
    }
}
