//! Library symbols in the app: indexing in the background, search hits, completion items, and
//! read-only tabs for library sources.

use super::App;
use crate::index::{self, Hit};
use crate::libs::{self, LibSym};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;

impl App {
    /// Indexes the project's libraries from the Gradle cache on a worker thread.
    pub(super) fn start_lib_index(&mut self, ctx: &egui::Context) {
        let Some(p) = &self.project else { return };
        let root = p.root.clone();
        let scripts: Vec<PathBuf> = p
            .files
            .iter()
            .filter(|f| f.extension().is_some_and(|e| e == "kts" || e == "gradle"))
            .cloned()
            .collect();
        let (tx, rx) = channel();
        let c = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(libs::index(&root, &scripts));
            c.request_repaint();
        });
        self.libs_rx = Some(rx);
    }

    pub(super) fn poll_libs(&mut self) {
        if let Some(rx) = &self.libs_rx
            && let Ok(l) = rx.try_recv()
        {
            self.status = format!(
                "Indexed {} library symbols from {} artifacts",
                l.syms.len(),
                l.artifacts
            );
            self.libs = std::sync::Arc::new(l);
            self.libs_rx = None;
            self.index.change(|i| i.generation += 1); // UI-call detection and annotations may change
        }
    }

    /// After a library hit opened `path`: the cursor goes to its one declaration named `name`
    /// ([`lib_decl_offset`]), found in the text the open already read (no new read).
    pub(super) fn goto_lib_decl(&mut self, path: &Path, name: &str) {
        // a file or line hit (`Foo.kt`, Go to Line) names no declaration: no walk over the scan
        if name.is_empty() || name.contains('.') {
            return;
        }
        if let Some(t) = self.tabs.get_mut(self.active).filter(|t| t.path == path)
            && is_lib_path(path)
            && let Some(at) = lib_decl_offset(&t.syms, name)
        {
            t.goto = Some(at);
        }
    }

    /// Library hits for Go to class / symbol, ranked like project hits.
    /// `qualified`: a qualifier (`ui.Main`) also matches the package ([`index::rank_qualified`]).
    pub(super) fn lib_hits(
        &self,
        q: &str,
        types_only: bool,
        qualified: bool,
        limit: usize,
    ) -> Vec<Hit> {
        if q.is_empty() {
            return Vec::new();
        }
        let items = self
            .libs
            .syms
            .iter()
            .filter(|s| !types_only || s.kind.is_type());
        let near = self.near();
        let tie = |a: &&LibSym, b: &&LibSym| lib_order(a, b, &near);
        let named = items.clone().map(|s| (&*s.package, None, &*s.name, s));
        qualified
            .then(|| index::rank_qualified(q, named, limit, tie))
            .flatten()
            .unwrap_or_else(|| index::rank_by_tie(q, items, |s| &s.name, limit, tie))
            .into_iter()
            .map(|(score, s)| lib_hit(s, score))
            .collect()
    }
}

/// Android Studio's order of library items with an equal score ([`index::same_name_order`]): of
/// one name, one with its source first. The SDK term (`SdkOrLibraryWeigher`) splits none: the
/// library list has no class of the SDK (`android.jar`).
fn lib_order(a: &LibSym, b: &LibSym, near: &dyn Fn(&Path) -> index::Near) -> Ordering {
    let n = |s: &LibSym| {
        hit_near(&s.source_path().unwrap_or_else(|| s.archive.to_path_buf()), near)
    };
    index::same_name_order(&a.name, &b.name, || {
        ((n(a), [&*a.package, "", &*a.name]), (n(b), [&*b.package, "", &*b.name]))
    })
}

/// [`index::Near`] of a hit's path: a library class without its source is no source
/// (the last term of [`index::Near`], `isCompiledWithoutSource`); the same key in the library part and in the merge.
pub(super) fn hit_near(p: &Path, near: &dyn Fn(&Path) -> index::Near) -> index::Near {
    let mut n = near(p);
    let binary = is_binary_archive(p);
    if binary {
        // a class hit in an archive is no module's, even when the archive is in the project
        // (Go to File lists the archive itself as a project file)
        n[3] = near(&PathBuf::from(format!("{}!/", p.display())))[3];
    }
    n[6] = !binary as u8;
    n
}

/// The declaration a library hit ([`lib_hit`], which has no offset: the index keeps no text)
/// opens at: the one top-level declaration named `name` that the index could list
/// (`read_sources`: no `private`, no `internal`). None or several (overloads, a class and its
/// factory function) give `None`: the file opens as before, never at a guessed line.
pub(super) fn lib_decl_offset(syms: &crate::kotlin::FileSyms, name: &str) -> Option<usize> {
    let mut d = syms.decls.iter().filter(|d| {
        d.name == name
            && d.container.is_none()
            && !d.has_modifier("private")
            && !d.has_modifier("internal")
    });
    match (d.next(), d.next()) {
        (Some(d), None) => Some(d.offset),
        _ => None,
    }
}

pub(super) fn lib_hit(s: &LibSym, score: u32) -> Hit {
    let what = if s.composable {
        "@Composable fun"
    } else {
        s.kind.label()
    };
    Hit {
        name: s.name.to_string(),
        detail: format!("{what}  {}  · {}", s.package, s.artifact),
        path: s.source_path().unwrap_or_else(|| s.archive.to_path_buf()),
        offset: 0,
        score,
    }
}

/// A file in a library archive (`x.jar!/a/B.java`); a project folder named `z!` is not.
pub(super) fn is_lib_path(p: &Path) -> bool {
    let s = p.to_string_lossy();
    let archive = |i: usize| [".jar", ".aar", ".zip"].iter().any(|e| s[..i].ends_with(e));
    s.match_indices("!/").any(|(i, _)| archive(i))
}

/// The archive of a file in a library archive (`x.jar` of `x.jar!/a/B.java`), the first part
/// named so with more after it; every name keeps its bytes.
pub(super) fn lib_archive(p: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut at = PathBuf::new();
    for c in p.components() {
        at.push(c);
        let name = c.as_os_str().as_bytes().strip_suffix(b"!");
        let archive = |n: &&[u8]| [&b".jar"[..], b".aar", b".zip"].iter().any(|e| n.ends_with(e));
        if let Some(n) = name.filter(archive)
            && at != p
        {
            return Some(at.with_file_name(std::ffi::OsStr::from_bytes(n)));
        }
    }
    None
}

/// A library file opened from a hit: archives without sources are not opened as text.
pub(super) fn is_binary_archive(path: &std::path::Path) -> bool {
    !libs::is_archive_path(path) && path.extension().is_some_and(|e| e == "jar" || e == "aar")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_library_hit_goes_to_its_one_declaration_and_never_guesses() {
        let at = |src: &str, name: &str| lib_decl_offset(&crate::kotlin::scan(src), name);
        let src = "package p\nclass Card {\n    fun Card() {}\n}\n";
        assert_eq!(at(src, "Card"), src.find("Card"), "a member of that name is not a rival");
        // overloads, or a class and its factory function: no certain line
        assert_eq!(at("package p\nfun map(a: Int) = 1\nfun map(a: String) = 2\n", "map"), None);
        assert_eq!(at("package p\ninterface Scope\nfun Scope(): Scope = TODO()\n", "Scope"), None);
        // what the index leaves out does not compete
        let src = "package p\nprivate fun go(a: Int) {}\nfun go() {}\n";
        assert_eq!(at(src, "go"), src.rfind("go"));
        assert_eq!(at("package p\ninternal fun go() {}\n", "go"), None);
        assert_eq!(at("package p\nclass Other\n", "Card"), None);
    }

    #[test]
    fn library_items_of_one_name_go_with_source_first() {
        let sym = |package: &str, name: &str, source: bool| LibSym {
            name: name.into(),
            package: package.into(),
            kind: crate::kotlin::Kind::Class,
            composable: false,
            archive: Path::new("/c/x.jar").into(),
            entry: source.then(|| format!("{}/{name}.java", package.replace('.', "/")).into()),
            artifact: "x".into(),
        };
        let near = |_: &Path| [0, 1, 0, 0, 0, 0, 1];
        // a package of the SDK's is no SDK class: with source first
        let (javax, lib) = (sym("javax.inject", "Inject", false), sym("zz.ui", "Inject", true));
        assert_eq!(lib_order(&javax, &lib, &near), Ordering::Greater);
        // with its source before without, before the qualified name
        let (with, without) = (sym("demo.x", "Card", true), sym("demo.a", "Card", false));
        assert_eq!(lib_order(&with, &without, &near), Ordering::Less);
        // else the qualified name
        let (a, b) = (sym("demo.a", "Card", true), sym("demo.b", "Card", true));
        assert_eq!(lib_order(&a, &b, &near), Ordering::Less);
        // the nearer before the qualified name: an open source file first
        let open = |p: &Path| [p.to_string_lossy().contains("demo/b/") as u8, 1, 0, 0, 0, 0, 1];
        assert_eq!(lib_order(&a, &b, &open), Ordering::Greater);
    }
}
