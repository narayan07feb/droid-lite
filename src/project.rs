//! Opens an Android / Gradle project folder: finds modules from settings.gradle(.kts) and lists source files.

use crate::lexer::{Tok, lex};
use std::path::{Path, PathBuf};

/// What tells a file's content changed without reading it: its size, modification time and,
/// on unix, inode and change time. A same-size edit that keeps the modification time (one
/// restored by a tool, or within one tick of a coarse clock) still moves the change time, and a
/// file saved by rename gets another inode.
pub type Stamp = (u64, Option<std::time::SystemTime>, [i64; 3]);

pub fn stamp(m: &std::fs::Metadata) -> Stamp {
    #[cfg(unix)]
    let more = {
        use std::os::unix::fs::MetadataExt;
        [m.ino() as i64, m.ctime(), m.ctime_nsec()]
    };
    #[cfg(not(unix))]
    let more = [0; 3];
    (m.len(), m.modified().ok(), more)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Module {
    /// Gradle path, e.g. `:feature:home`. The root project is `:`.
    pub name: String,
    pub dir: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct Project {
    pub root: PathBuf,
    pub name: String,
    pub modules: Vec<Module>,
    /// Source and build files, sorted.
    pub files: Vec<PathBuf>,
    /// The open walk's files of every other kind (scripts, configs, assets), sorted: names only,
    /// for Go to File; never read or indexed.
    pub other: std::sync::Arc<Vec<PathBuf>>,
    /// [`letters`] of each [`Project::other`] entry's name and of its path from the root's
    /// parent: Go to File skips an entry that lacks a letter of the query. Kept by
    /// [`Project::other_changed`].
    pub other_letters: std::sync::Arc<Vec<(u64, u64)>>,
    /// A number new at each [`Project::other_changed`], unique across projects: a ranking of
    /// `other` made from an older list is stale.
    pub other_gen: u64,
    /// Module directory → index in `modules`, so `module_of` walks up a path instead of
    /// testing every module (578 modules × 11 721 files took 651 ms; now ~10 ms).
    module_dirs: std::collections::HashMap<PathBuf, usize>,
}

const EXTENSIONS: &[&str] = &[
    "kt",
    "kts",
    "java",
    "xml",
    "gradle",
    "toml",
    "properties",
    "json",
    "md",
    "pro",
    "txt",
    "stability",
];

/// Folder names the file list leaves out: build output, tool folders, and every hidden name (one
/// starting with '.', e.g. `.gradle`, `.idea`, `.git`, `.cxx`, `.kotlin`). `open`, `accepts` and
/// `droid-lite serve` share it; the VS Code extension mirrors it.
pub const SKIPPED_NAMES: [&str; 2] = ["build", "node_modules"];

/// Whether a file or folder name is left out of the file list (see [`SKIPPED_NAMES`]).
pub fn skipped_name(name: &str) -> bool {
    name.starts_with('.') || SKIPPED_NAMES.contains(&name)
}

/// Whether a path relative to the project root is left out: any part of it is a skipped name.
pub fn skipped(rel: &Path) -> bool {
    rel.components().any(|c| match c {
        std::path::Component::Normal(n) => skipped_name(&n.to_string_lossy()),
        _ => false,
    })
}

/// Every file under `dir` (the project root, or a folder created, moved or renamed in it) that is
/// not left out by [`skipped_name`] or `.gitignore`. `dir` itself is not checked.
pub fn walk(dir: &Path) -> impl Iterator<Item = PathBuf> {
    walk_where(dir, |_| true)
}

/// The files of [`walk`] from `root` that are under one of `dirs`: the same walk, which enters
/// only the folders on the way to `dirs` and what is under them. So `.gitignore` files above the
/// root, nested repositories, skipped names and links (never followed) count as at open.
pub fn walk_only(root: &Path, dirs: Vec<PathBuf>) -> impl Iterator<Item = PathBuf> {
    walk_where(root, move |p| dirs.iter().any(|d| d.starts_with(p) || p.starts_with(d)))
}

fn walk_where(
    dir: &Path,
    enter: impl Fn(&Path) -> bool + Send + Sync + 'static,
) -> impl Iterator<Item = PathBuf> {
    ignore::WalkBuilder::new(dir)
        .hidden(true)
        .filter_entry(move |e| {
            e.depth() == 0
                || !e.file_name().to_str().is_some_and(skipped_name) && enter(e.path())
        })
        .build()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .map(|e| e.into_path())
}

/// Whether a file under `root` that appeared later belongs in the file list by its name alone (the
/// same rules as [`Project::open`]: no skipped folder on its way, a listed extension). See
/// [`git_ignored`] for the `.gitignore` half of the walk's rules.
pub fn accepts_in(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|rel| !skipped(rel) && indexed_kind(path))
}

/// The ASCII letters and digits of `s`, folded to lower case, one bit each. A text outside ASCII
/// has every bit (its letters may fold to any). `.`, `_`, `-` and the rest count for nothing: a
/// query's separators need not be in the name.
pub fn letters(s: &str) -> u64 {
    if !s.is_ascii() {
        return u64::MAX;
    }
    s.bytes().fold(0, |m, b| {
        m | match b.to_ascii_lowercase() {
            c @ b'a'..=b'z' => 1 << (c - b'a'),
            c @ b'0'..=b'9' => 1 << (26 + c - b'0'),
            _ => 0,
        }
    })
}

/// Whether a file's extension is one the file list reads and indexes (the rest go to
/// [`Project::other`]).
pub fn indexed_kind(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.contains(&e))
}

/// Whether [`walk`] from `root` leaves `path` (a file or folder under it) out by an ignore file:
/// `.ignore`, and in a git repository `.gitignore` of each folder from `root` down (the deepest
/// match wins), `.git/info/exclude` and the global gitignore. A part of its path left out leaves it
/// out too, as the walk never enters that folder.
pub fn git_ignored(root: &Path, path: &Path) -> bool {
    use ignore::gitignore::{Gitignore, GitignoreBuilder};
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    let in_git = root.ancestors().any(|a| a.join(".git").exists());
    let load = |base: &Path, file: &Path| -> Option<Gitignore> {
        if !file.is_file() {
            return None;
        }
        let mut b = GitignoreBuilder::new(base);
        b.add(file);
        b.build().ok()
    };
    // lowest first: the global gitignore, then the repository's exclude file
    let mut last: Vec<Gitignore> = Vec::new();
    if in_git {
        last.push(Gitignore::global().0);
        last.extend(load(root, &root.join(".git/info/exclude")));
    }
    let (mut ignores, mut gitignores): (Vec<Gitignore>, Vec<Gitignore>) = (Vec::new(), Vec::new());
    let parts: Vec<_> = rel.components().collect();
    let mut cur = root.to_path_buf();
    for (i, c) in parts.iter().enumerate() {
        ignores.extend(load(&cur, &cur.join(".ignore")));
        if in_git {
            gitignores.extend(load(&cur, &cur.join(".gitignore")));
        }
        cur.push(c);
        let is_dir = i + 1 < parts.len() || cur.is_dir();
        // as the walk ranks them: `.ignore` over `.gitignore` over exclude over global, the deepest first
        let verdict = ignores
            .iter()
            .rev()
            .chain(gitignores.iter().rev())
            .chain(last.iter().rev())
            .map(|g| g.matched(&cur, is_dir))
            .find(|m| !m.is_none());
        if verdict.is_some_and(|m| m.is_ignore()) {
            return true;
        }
    }
    false
}

pub fn is_code(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("kt" | "kts" | "java")
    )
}

/// A text for people: a class named in it is a word, not a use. (R8 rules may be a `.txt` file.)
pub fn is_prose(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    name.ends_with(".md")
        || name.ends_with(".txt") && !name.contains("rules") && !name.contains("proguard")
}

impl Project {
    pub fn open(root: &Path) -> Project {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let settings = ["settings.gradle.kts", "settings.gradle"]
            .iter()
            .map(|f| root.join(f))
            .find(|p| p.exists());
        let src = settings
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default();
        let name = settings_name(&src).unwrap_or_else(|| {
            root.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
        let mut modules: Vec<Module> = included_modules(&src)
            .into_iter()
            .map(|m| Module {
                dir: root.join(m.trim_start_matches(':').replace(':', "/")),
                name: m,
            })
            .filter(|m| m.dir.is_dir())
            .collect();
        if ["build.gradle.kts", "build.gradle"]
            .iter()
            .any(|f| root.join(f).exists())
            || modules.is_empty()
        {
            modules.insert(
                0,
                Module {
                    name: ":".into(),
                    dir: root.clone(),
                },
            );
        }
        let (mut files, mut other): (Vec<PathBuf>, Vec<PathBuf>) =
            walk(&root).partition(|p| indexed_kind(p));
        files.sort();
        other.sort();
        let module_dirs = modules
            .iter()
            .enumerate()
            .map(|(i, m)| (m.dir.clone(), i))
            .collect();
        let mut p = Project {
            root,
            name,
            modules,
            files,
            other: other.into(),
            other_letters: Default::default(),
            other_gen: 0,
            module_dirs,
        };
        p.other_changed();
        p
    }

    /// Makes [`Project::other_letters`] again, after [`Project::other`] changed.
    pub fn other_changed(&mut self) {
        static GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        self.other_gen = GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let base = self.root.parent().unwrap_or(&self.root);
        self.other_letters = self
            .other
            .iter()
            .map(|p| {
                let name = p.file_name().unwrap_or_default().to_string_lossy();
                (letters(&name), letters(&p.strip_prefix(base).unwrap_or(p).to_string_lossy()))
            })
            .collect::<Vec<_>>()
            .into();
    }

    /// A copy that keeps the root and modules but not the file list, cheap to move to a worker.
    pub fn without_files(&self) -> Self {
        Self {
            root: self.root.clone(),
            name: self.name.clone(),
            modules: self.modules.clone(),
            files: Vec::new(),
            other: Default::default(),
            other_letters: Default::default(),
            other_gen: 0,
            module_dirs: self.module_dirs.clone(),
        }
    }

    /// The module that owns `path`: the one with the longest matching directory.
    pub fn module_of(&self, path: &Path) -> Option<&Module> {
        path.ancestors()
            .find_map(|a| self.module_dirs.get(a))
            .map(|&i| &self.modules[i])
    }

    /// Whether a file that appeared later belongs in the file list (same rules as `open`).
    pub fn accepts(&self, path: &Path) -> bool {
        accepts_in(&self.root, path)
    }

    pub fn gradlew(&self) -> PathBuf {
        self.root.join("gradlew")
    }
}

/// Every `":module"` string passed to `include(...)` / `include "..."` in a settings file.
pub fn included_modules(settings: &str) -> Vec<String> {
    let t = lex(settings);
    let mut out = Vec::new();
    let mut inside = false;
    for (i, tok) in t.iter().enumerate() {
        let w = &settings[tok.range.clone()];
        if tok.kind == Tok::Ident {
            inside = w == "include";
            continue;
        }
        if inside && tok.kind == Tok::Str {
            let m = w.trim_matches(|c| c == '"' || c == '\'');
            if !m.is_empty() && !m.contains('$') {
                out.push(if m.starts_with(':') {
                    m.to_string()
                } else {
                    format!(":{m}")
                });
            }
        }
        if tok.kind == Tok::Keyword
            || (w == ")"
                && t.get(i + 1)
                    .is_none_or(|n| settings[n.range.clone()].ne(",")))
        {
            inside = false;
        }
    }
    out.dedup();
    out
}

fn settings_name(settings: &str) -> Option<String> {
    let line = settings
        .lines()
        .find(|l| l.trim_start().starts_with("rootProject.name"))?;
    let v = line
        .split('=')
        .nth(1)?
        .trim()
        .trim_matches(|c| c == '"' || c == '\'');
    Some(v.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_fold_case_and_leave_out_separators() {
        assert_eq!(letters("Ab-9.z_"), letters("abz9"));
        assert_eq!(letters(""), 0);
        assert_eq!(letters("é"), u64::MAX);
        assert_ne!(letters("a") & letters("b"), letters("a"));
    }

    #[test]
    fn prose_is_markdown_and_text_files_without_rules() {
        let prose = |f: &str| is_prose(Path::new("/p").join(f).as_path());
        assert!(prose("README.md") && prose("store/notes.txt"));
        assert!(!prose("proguard-rules.txt") && !prose("consumer-rules.txt"));
        assert!(!prose("rules.pro") && !prose("A.kt") && !prose("res/layout/a.xml"));
    }

    #[test]
    fn reads_kts_and_groovy_includes() {
        let kts = "rootProject.name = \"Shop\"\ninclude(\":app\")\ninclude(\n  \":core:ui\",\n  \":feature:home\",\n)\n// include(\":old\")\nincludeBuild(\"build-logic\")\n";
        assert_eq!(
            included_modules(kts),
            vec![":app", ":core:ui", ":feature:home"]
        );
        assert_eq!(settings_name(kts).as_deref(), Some("Shop"));
        assert_eq!(
            included_modules("include ':app', ':lib'\ninclude 'data'\n"),
            vec![":app", ":lib", ":data"]
        );
    }

    #[test]
    fn opens_a_project_folder() {
        let dir = std::env::temp_dir().join(format!("droid-lite-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("app/src/main/java/a")).unwrap();
        std::fs::create_dir_all(dir.join("app/build/gen")).unwrap();
        std::fs::write(
            dir.join("settings.gradle.kts"),
            "include(\":app\", \":missing\")",
        )
        .unwrap();
        std::fs::write(dir.join("build.gradle.kts"), "").unwrap();
        std::fs::write(dir.join("app/src/main/java/a/Main.kt"), "fun main() {}").unwrap();
        std::fs::write(dir.join("app/build/gen/Gen.kt"), "").unwrap();
        let p = Project::open(&dir);
        assert_eq!(
            p.modules
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>(),
            vec![":", ":app"]
        );
        let rel: Vec<_> = p
            .files
            .iter()
            .map(|f| {
                f.strip_prefix(&p.root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(
            rel,
            vec![
                "app/src/main/java/a/Main.kt",
                "build.gradle.kts",
                "settings.gradle.kts"
            ]
        );
        assert_eq!(p.module_of(&p.files[0]).unwrap().name, ":app");
        assert!(p.accepts(&p.root.join("app/src/main/java/a/New.kt")));
        assert!(!p.accepts(&p.root.join("app/build/gen/New.kt")));
        assert!(!p.accepts(&p.root.join(".idea/misc.xml")));
        assert!(!p.accepts(Path::new("/elsewhere/A.kt")));
        std::fs::remove_dir_all(&dir).ok();
    }
}
