//! Library symbols from the Gradle cache: the project's dependencies (version catalog and build
//! scripts, plus their `.pom` dependencies) are read from `~/.gradle/caches/modules-2/files-2.1`.
//! Source jars give full declarations; class jars and aars give class names and Kotlin top-level
//! functions (`TextKt.Text`, marked when `@Composable`).

use crate::classfile::{self, ClassKind};
use crate::kotlin::Kind;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct LibSym {
    pub name: Arc<str>,
    pub package: Arc<str>,
    pub kind: Kind,
    pub composable: bool,
    /// The jar (or aar) it came from.
    pub archive: Arc<Path>,
    /// Its source file inside a `-sources.jar`, when one exists.
    pub entry: Option<Arc<str>>,
    pub artifact: Arc<str>,
}

impl LibSym {
    pub fn qualified(&self) -> String {
        if self.package.is_empty() {
            self.name.to_string()
        } else {
            format!("{}.{}", self.package, self.name)
        }
    }
    /// The read-only location to open: `archive!/entry`.
    pub fn source_path(&self) -> Option<PathBuf> {
        self.entry
            .as_ref()
            .map(|e| PathBuf::from(format!("{}!/{e}", self.archive.display())))
    }
}

#[derive(Default)]
pub struct Libraries {
    pub syms: Vec<LibSym>,
    by_name: HashMap<Arc<str>, Vec<u32>>,
    ambiguous: HashSet<String>,
    competing: HashMap<Arc<str>, HashSet<Arc<str>>>,
    archives: HashMap<Arc<str>, Vec<Arc<Path>>>,
    pub artifacts: usize,
}

impl Libraries {
    pub fn named(&self, name: &str) -> impl Iterator<Item = &LibSym> {
        self.by_name
            .get(name)
            .into_iter()
            .flatten()
            .map(|&i| &self.syms[i as usize])
    }
    /// Ordinary search collapses repeated symbols. Chains need to know when it did.
    pub fn ambiguous(&self, qualified: &str) -> bool {
        self.ambiguous.contains(qualified)
    }

    pub fn competing_packages(&self, name: &str) -> impl Iterator<Item = &str> {
        self.competing.get(name).into_iter().flatten().map(|p| &**p)
    }

    pub fn archives(&self, artifact: &str) -> impl Iterator<Item = &Path> {
        self.archives.get(artifact).into_iter().flatten().map(|p| &**p)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.by_name.keys().map(|k| &**k)
    }
}

/// One symbol as read from an artifact (and as stored in the disk cache).
#[derive(Debug, PartialEq)]
struct Row {
    kind: Kind,
    composable: bool,
    chain_only: bool,
    /// Index into the artifact's files: the archive it came from.
    file: usize,
    package: String,
    name: String,
    entry: Option<String>,
}

pub fn gradle_home() -> PathBuf {
    std::env::var_os("DROID_LITE_GRADLE_HOME")
        .or_else(|| std::env::var_os("GRADLE_USER_HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".gradle")
        })
}

/// (group, artifact, version) declared by the project: catalog entries and `"g:a:v"` strings.
pub fn direct_deps(root: &Path, scripts: &[PathBuf]) -> Vec<(String, String, Option<String>)> {
    let mut out = Vec::new();
    if let Ok(toml) = std::fs::read_to_string(root.join("gradle/libs.versions.toml")) {
        let mut versions = HashMap::new();
        let mut section = "";
        for line in toml.lines() {
            let t = line.trim();
            if let Some(s) = t.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
                section = s.trim();
                continue;
            }
            let Some((key, value)) = t.split_once('=') else {
                continue;
            };
            let quoted = |k: &str| {
                value
                    .split(&format!("{k} = \""))
                    .nth(1)
                    .or_else(|| value.split(&format!("{k}=\"")).nth(1))
                    .and_then(|r| r.split('"').next())
                    .map(String::from)
            };
            match section {
                "versions" => {
                    versions.insert(
                        key.trim().to_string(),
                        value.trim().trim_matches('"').to_string(),
                    );
                }
                "libraries" => {
                    let version = quoted("version")
                        .or_else(|| quoted("version.ref").and_then(|r| versions.get(&r).cloned()));
                    if let Some(m) = quoted("module") {
                        if let Some((g, a)) = m.split_once(':') {
                            out.push((g.to_string(), a.to_string(), version));
                        }
                    } else if let (Some(g), Some(a)) = (quoted("group"), quoted("name")) {
                        out.push((g, a, version));
                    } else if let Some(s) = value
                        .trim()
                        .strip_prefix('"')
                        .and_then(|v| v.strip_suffix('"'))
                    {
                        let p: Vec<&str> = s.split(':').collect();
                        if p.len() >= 2 {
                            out.push((p[0].into(), p[1].into(), p.get(2).map(|v| v.to_string())));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    for s in scripts {
        let Ok(text) = std::fs::read_to_string(s) else {
            continue;
        };
        for lit in text.split('"').skip(1).step_by(2) {
            let p: Vec<&str> = lit.split(':').collect();
            if p.len() == 3
                && p.iter()
                    .all(|x| !x.is_empty() && !x.contains(' ') && !x.contains('$'))
                && p[0].contains('.')
            {
                out.push((p[0].into(), p[1].into(), Some(p[2].into())));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

type VersionKey = (Vec<u64>, bool, (String, Vec<u64>));

/// Version strings compared by their numbers (1.10 > 1.9); a release beats its pre-releases
/// (1.10.0 > 1.10.0-alpha01), and those compare by stage and numbers (alpha.9 < alpha.14 < beta01 < RC).
/// `-android` and `-jre` (Guava) are two builds of one version: equal.
fn version_key(v: &str) -> VersionKey {
    let (main, pre) = v.split_once('-').unwrap_or((v, ""));
    let stage: String = pre.chars().take_while(char::is_ascii_alphabetic).collect::<String>().to_lowercase();
    let numbers = pre.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect();
    (
        main.split('.')
            .take(4)
            .map(|s| s.parse().unwrap_or(0))
            .collect(),
        pre.is_empty(),
        if matches!(stage.as_str(), "android" | "jre") { Default::default() } else { (stage, numbers) },
    )
}

struct Artifact {
    id: String,
    files: Vec<PathBuf>,
}

/// The cached versions of `group:name`, the best for `asked` first: that version, then those above it
/// from the lowest (a later, higher ask that is cached then still counts), then the older ones from the
/// newest. No version, `1.+`, a range or a commit has no place in that order: the newest first.
fn cached_versions(cache: &Path, group: &str, name: &str, asked: Option<&str>) -> Vec<String> {
    let mut versions: Vec<String> = std::fs::read_dir(cache.join(group).join(name))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    versions.sort_by_key(|v| version_key(v));
    let plain = |v: &&str| v.split('-').next().is_some_and(|m| m.split('.').all(|n| n.parse::<u64>().is_ok()));
    let older = asked.filter(plain).map(version_key).map_or(versions.len(), |a| versions.partition_point(|v| version_key(v) < a));
    versions[..older].reverse();
    versions.rotate_left(older);
    versions.sort_by_key(|v| Some(v.as_str()) != asked);
    versions
}

fn files_of(cache: &Path, group: &str, name: &str, version: &str) -> Vec<PathBuf> {
    std::fs::read_dir(cache.join(group).join(name).join(version))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .flat_map(|h| std::fs::read_dir(h.path()).into_iter().flatten().filter_map(Result::ok).map(|f| f.path()))
        .collect()
}

/// The files of the best cached version of `group:name` for `version`.
fn version_files(
    cache: &Path,
    group: &str,
    name: &str,
    version: Option<&str>,
) -> Option<(String, Vec<PathBuf>)> {
    let chosen = cached_versions(cache, group, name, version).into_iter().next()?;
    Some((format!("{group}:{name}:{chosen}"), files_of(cache, group, name, &chosen)))
}

/// The best cached version of `group:name` for `version` that has code (a jar or an aar).
fn version_with_code(cache: &Path, group: &str, name: &str, version: Option<&str>) -> Option<(String, Vec<PathBuf>)> {
    cached_versions(cache, group, name, version).into_iter().find_map(|v| {
        let files = files_of(cache, group, name, &v);
        has_code(&files).then(|| (format!("{group}:{name}:{v}"), files))
    })
}

/// A jar or an aar, not a multiplatform root's `-metadata` jar (common declarations, no JVM code)
/// nor a `-javadoc` jar (HTML).
fn has_code(files: &[PathBuf]) -> bool {
    files.iter().any(|f| {
        f.extension().is_some_and(|e| e == "jar" || e == "aar")
            && !f.file_name().is_some_and(|n| {
                let n = n.to_string_lossy();
                n.contains("-metadata-") || n.ends_with("-javadoc.jar")
            })
    })
}

/// `group:name` in the cache. A Kotlin Multiplatform root keeps its pom (for the dependencies)
/// and takes the code from its `-android` or `-jvm` variant.
fn find_artifact(cache: &Path, group: &str, name: &str, version: Option<&str>) -> Option<Artifact> {
    let root = version_files(cache, group, name, version);
    if let Some((id, files)) = &root
        && has_code(files)
    {
        return Some(Artifact {
            id: id.clone(),
            files: files.clone(),
        });
    }
    let variant = ["-android", "-jvm"].iter().find_map(|s| {
        version_files(cache, group, &format!("{name}{s}"), version).filter(|(_, f)| has_code(f))
    });
    match (root, variant) {
        (Some((_, mut files)), Some((id, code))) => {
            files.extend(code);
            Some(Artifact { id, files })
        }
        (None, Some((id, files))) => Some(Artifact { id, files }),
        // no code in the wanted version nor a -android/-jvm variant (Gradle resolved this version but
        // used another one): the best cached version with code, so the library is not lost
        // (its pom and .module still say what the wanted version depends on)
        (Some((id, mut files)), None) => match version_with_code(cache, group, name, version) {
            Some((id, code)) => {
                files.retain(|f| !f.extension().is_some_and(|e| e == "jar" || e == "aar"));
                files.extend(code);
                Some(Artifact { id, files })
            }
            None => Some(Artifact { id, files }),
        },
        (None, None) => None,
    }
}

/// What a Gradle `.module` file's Android runtime variant (else its JVM one) points to: the module
/// that has its code (`available-at`) and its dependencies. A Compose Multiplatform root such as
/// `org.jetbrains.compose.runtime:runtime` has no `-android` artifact: its Android variant depends
/// on `androidx.compose.runtime:runtime`, which only this file says.
fn module_android_deps(module: &str) -> Vec<(String, String, Option<String>)> {
    let Ok(m) = serde_json::from_str::<serde_json::Value>(module) else {
        return Vec::new();
    };
    let variants = m["variants"].as_array().map(Vec::as_slice).unwrap_or_default();
    let Some(v) = ["androidJvm", "jvm"].iter().find_map(|p| {
        let mut runtime: Vec<&serde_json::Value> = variants
            .iter()
            .filter(|v| {
                v["attributes"]["org.jetbrains.kotlin.platform.type"] == *p
                    && v["attributes"]["org.gradle.usage"] == "java-runtime"
            })
            .collect();
        // an Android library publishes debug and release variants: release, like a release build
        runtime.sort_by_key(|v| !v["name"].as_str().unwrap_or("").starts_with("release"));
        runtime.first().copied()
    }) else {
        return Vec::new();
    };
    let coord = |d: &serde_json::Value| -> Option<(String, String, Option<String>)> {
        let ver = &d["version"];
        let version = ver.as_str().or_else(|| ["strictly", "requires", "prefers"].iter().find_map(|k| ver[k].as_str()));
        Some((d["group"].as_str()?.into(), d["module"].as_str()?.into(), version.map(String::from)))
    };
    let deps = v["dependencies"].as_array().map(Vec::as_slice).unwrap_or_default();
    coord(&v["available-at"]).into_iter().chain(deps.iter().filter_map(coord)).collect()
}

/// `<dependency>` entries of a pom that ship with the library (compile / runtime, not optional).
fn pom_deps(pom: &str) -> Vec<(String, String, Option<String>)> {
    let tag = |block: &str, t: &str| {
        block
            .split(&format!("<{t}>"))
            .nth(1)
            .and_then(|r| r.split(&format!("</{t}>")).next())
            .map(|s| s.trim().to_string())
    };
    pom.split("<dependency>")
        .skip(1)
        .filter_map(|b| {
            let b = b.split("</dependency>").next()?;
            if matches!(tag(b, "scope").as_deref(), Some("test" | "provided"))
                || tag(b, "optional").as_deref() == Some("true")
            {
                return None;
            }
            // `[1.2]` is exactly 1.2 (AndroidX pins the libraries of one group so); a range says no version
            let v = tag(b, "version")
                .map(|v| v.strip_prefix('[').and_then(|r| r.strip_suffix(']')).map_or(v.clone(), String::from))
                .filter(|v| !v.contains(['$', '[', '(', ',']));
            Some((tag(b, "groupId")?, tag(b, "artifactId")?, v))
        })
        .collect()
}

/// One entry per library (`group:name` of the artifact found), its highest version, in the order
/// found: a multiplatform root (`ui-test`) gives its -android variant, which a pom can ask for again
/// by its own name (`ui-test-android`), and the same archive read twice made all its names ambiguous.
fn one_per_library(mut arts: Vec<Artifact>) -> Vec<Artifact> {
    let mut best: HashMap<&str, (usize, VersionKey)> = HashMap::new();
    for (i, a) in arts.iter().enumerate() {
        let (lib, v) = a.id.rsplit_once(':').unwrap_or((&a.id, ""));
        let v = version_key(v);
        if best.get(lib).is_none_or(|(_, had)| v > *had) {
            best.insert(lib, (i, v));
        }
    }
    let keep: HashSet<usize> = best.into_values().map(|(i, _)| i).collect();
    let mut i = 0;
    arts.retain(|_| {
        i += 1;
        keep.contains(&(i - 1))
    });
    arts
}

/// Follows the dependencies breadth first and reads every artifact's symbols.
pub fn index(root: &Path, scripts: &[PathBuf]) -> Libraries {
    let arts = one_per_library(resolve(root, scripts, 800));
    let rows = read_all(&arts, cache_dir().as_deref());
    // strings repeat a lot (packages, names, archives): keep one copy of each
    let mut pool: HashSet<Arc<str>> = HashSet::new();
    let mut atom = |s: &str| -> Arc<str> {
        if let Some(a) = pool.get(s) {
            return a.clone();
        }
        let a: Arc<str> = s.into();
        pool.insert(a.clone());
        a
    };
    let mut libs = Libraries {
        artifacts: arts.len(),
        ..Default::default()
    };
    let mut seen = HashSet::new();
    for (art, rows) in arts.iter().zip(rows) {
        if libs.syms.len() > 300_000 {
            break;
        }
        let artifact = atom(&art.id);
        let archives: Vec<Arc<Path>> = art.files.iter().map(|f| f.as_path().into()).collect();
        libs.archives.insert(artifact.clone(), archives.clone());
        for r in rows {
            let (package, name) = (atom(&r.package), atom(&r.name));
            if r.chain_only {
                libs.competing.entry(name).or_default().insert(package);
                continue;
            }
            // the same class can come from two artifacts (an old and a new name): keep one
            if !seen.insert((package.clone(), name.clone(), r.kind, r.composable)) {
                let qualified = if package.is_empty() { name.to_string() } else { format!("{package}.{name}") };
                libs.ambiguous.insert(qualified);
                continue;
            }
            libs.by_name
                .entry(name.clone())
                .or_default()
                .push(libs.syms.len() as u32);
            libs.syms.push(LibSym {
                name,
                package,
                kind: r.kind,
                composable: r.composable,
                archive: archives[r.file].clone(),
                entry: r.entry.as_deref().map(&mut atom),
                artifact: artifact.clone(),
            });
        }
    }
    libs
}

/// The class files (jars and aars, no sources) of the project's dependencies and theirs, from the
/// Gradle cache (read only): what a preview compiles and runs against.
pub fn class_archives(root: &Path, scripts: &[PathBuf]) -> Vec<PathBuf> {
    let files: Vec<PathBuf> = resolve(root, scripts, 5000)
        .into_iter()
        .flat_map(|a| a.files)
        .filter(|f| {
            let name = f.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
            (name.ends_with(".jar") || name.ends_with(".aar"))
                && !name.ends_with("-sources.jar")
                && !name.ends_with("-javadoc.jar")
        })
        .collect();
    one_version_each(files)
}

/// One version of each `group/name` (the highest): an artifact can come twice, directly and through
/// a multiplatform root, and two versions of one class on a classpath break at run time.
fn one_version_each(files: Vec<PathBuf>) -> Vec<PathBuf> {
    // …/files-2.1/<group>/<name>/<version>/<hash>/<file>
    let parts = |f: &Path| -> Option<(String, String)> {
        let version = f.parent()?.parent()?;
        let name = version.parent()?;
        Some((name.to_string_lossy().into_owned(), version.file_name()?.to_string_lossy().into_owned()))
    };
    let mut best: HashMap<String, String> = HashMap::new();
    for f in &files {
        if let Some((ga, v)) = parts(f)
            && best.get(&ga).is_none_or(|b| version_key(&v) > version_key(b))
        {
            best.insert(ga, v);
        }
    }
    let mut seen = HashSet::new();
    files
        .into_iter()
        .filter(|f| parts(f).is_none_or(|(ga, v)| best.get(&ga) == Some(&v)))
        .filter(|f| seen.insert(f.clone()))
        .collect()
}

/// The project's dependencies and theirs (from the `.pom` files), at most `limit` (the symbol index
/// keeps 800 for its memory; a preview needs them all to compile).
fn resolve(root: &Path, scripts: &[PathBuf], limit: usize) -> Vec<Artifact> {
    resolve_from(direct_deps(root, scripts), limit)
}

/// The class files of these coordinates and their pom dependencies, from the Gradle cache (read only).
pub fn closure_archives(coords: Vec<(String, String, Option<String>)>) -> Vec<PathBuf> {
    resolve_from(coords, 200)
        .into_iter()
        .flat_map(|a| a.files)
        .filter(|f| {
            let n = f.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
            n.ends_with(".jar") && !n.ends_with("-sources.jar") && !n.ends_with("-javadoc.jar")
        })
        .collect()
}

fn resolve_from(start: Vec<(String, String, Option<String>)>, limit: usize) -> Vec<Artifact> {
    let cache = gradle_home().join("caches/modules-2/files-2.1");
    let mut queue: VecDeque<(String, String, Option<String>)> = start.into();
    let mut arts: Vec<Artifact> = Vec::new();
    // per group:name its place in `arts` (none: not in the cache) and the highest version asked for or
    // found. Gradle keeps the highest, and so do we, with what that version depends on (the first one
    // met could be older than what another library needs, e.g. androidx.activity for activity-compose). A
    // version only goes up, so a circle of dependencies ends too.
    let mut best: HashMap<String, (Option<usize>, VersionKey)> = HashMap::new();
    while let Some((g, a, v)) = queue.pop_front() {
        let ga = format!("{g}:{a}");
        let asked = v.as_deref().map(version_key);
        let place = match best.get(&ga) {
            Some((Some(i), had)) if asked.as_ref() > Some(had) => Some(*i),
            None if arts.len() < limit => None,
            _ => continue,
        };
        let Some(art) = find_artifact(&cache, &g, &a, v.as_deref()) else {
            best.entry(ga).or_default();
            continue;
        };
        for f in &art.files {
            if f.extension().is_some_and(|e| e == "pom")
                && let Ok(p) = std::fs::read_to_string(f)
            {
                queue.extend(pom_deps(&p));
            } else if f.extension().is_some_and(|e| e == "module")
                // only a root with no code of its own (no -android / -jvm artifact either) needs it
                && !has_code(&art.files)
                && let Ok(m) = std::fs::read_to_string(f)
            {
                queue.extend(module_android_deps(&m));
            }
        }
        let found = version_key(art.id.rsplit(':').next().unwrap_or(""));
        let had = asked.unwrap_or_default().max(found);
        best.insert(ga, (Some(place.unwrap_or(arts.len())), had));
        match place {
            Some(i) => arts[i] = art,
            None => arts.push(art),
        }
    }
    arts
}

/// Reads every artifact on all cores, each from the disk cache when it has one.
fn read_all(arts: &[Artifact], cache: Option<&Path>) -> Vec<Vec<Row>> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(8);
    let mut out: Vec<(usize, Vec<Row>)> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                s.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(art) = arts.get(i) else { break };
                        done.push((i, cached_rows(art, cache)));
                    }
                    done
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_default())
            .collect()
    });
    out.sort_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, rows)| rows).collect()
}

/// Gradle never changes a downloaded artifact, so its symbols are read once and kept on disk.
/// `DROID_LITE_CACHE_DIR`, else `~/Library/Caches/droid-lite`.
fn cache_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("DROID_LITE_CACHE_DIR") {
        return Some(PathBuf::from(d).join("libs"));
    }
    if cfg!(test) {
        return None;
    }
    let home = PathBuf::from(std::env::var_os("HOME")?);
    Some(home.join("Library/Caches/droid-lite/libs"))
}

const KINDS: [Kind; 7] = [
    Kind::Class,
    Kind::Interface,
    Kind::Object,
    Kind::Enum,
    Kind::Fun,
    Kind::Property,
    Kind::TypeAlias,
];
const CACHE_VERSION: &str = "droid-lite libs 3";

/// What the cache entry must match: the files with their size and change time.
fn cache_key(art: &Artifact) -> String {
    let mut key = format!("{CACHE_VERSION}\t{}", art.id);
    for f in &art.files {
        let m = f.metadata().ok();
        let len = m.as_ref().map_or(0, |m| m.len());
        let mtime = m
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        key += &format!("\t{}|{len}|{mtime}", f.display());
    }
    key
}

fn cached_rows(art: &Artifact, cache: Option<&Path>) -> Vec<Row> {
    let Some(dir) = cache else {
        return read_artifact(art);
    };
    let key = cache_key(art);
    let file = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut h);
        dir.join(format!("{:016x}.tsv", h.finish()))
    };
    if let Some(rows) = std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| parse_cache(&t, &key, art.files.len()))
    {
        return rows;
    }
    let rows = read_artifact(art);
    if let Some(text) = write_cache(&rows, &key) {
        // write then rename, so a reader never sees half a file
        let tmp = file.with_extension(format!("tmp{}", std::process::id()));
        if std::fs::create_dir_all(dir).is_ok() && std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &file);
        }
    }
    rows
}

/// `key` on the first line, then one `kind composable file package name entry` row per line.
/// None when a field has a tab or a line break (that artifact is then not cached).
fn write_cache(rows: &[Row], key: &str) -> Option<String> {
    let mut out = format!("{key}\n");
    for r in rows {
        let entry = r.entry.as_deref().unwrap_or("");
        if [r.package.as_str(), &r.name, entry]
            .iter()
            .any(|f| f.contains(['\t', '\n', '\r']))
        {
            return None;
        }
        let kind = KINDS.iter().position(|k| *k == r.kind)?;
        out += &format!(
            "{kind}\t{}\t{}\t{}\t{}\t{entry}\n",
            u8::from(r.composable) + 2 * u8::from(r.chain_only),
            r.file,
            r.package,
            r.name
        );
    }
    Some(out)
}

/// The rows of a cache file, or None when it is for other files or damaged.
fn parse_cache(text: &str, key: &str, files: usize) -> Option<Vec<Row>> {
    let mut lines = text.split('\n');
    if lines.next()? != key || !text.ends_with('\n') {
        return None;
    }
    lines
        .filter(|l| !l.is_empty())
        .map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            let [kind, comp, file, package, name, entry] = f[..] else {
                return None;
            };
            let file: usize = file.parse().ok()?;
            Some(Row {
                kind: *KINDS.get(kind.parse::<usize>().ok()?)?,
                composable: comp == "1",
                chain_only: comp == "2",
                file: (file < files).then_some(file)?,
                package: package.into(),
                name: name.into(),
                entry: (!entry.is_empty()).then(|| entry.into()),
            })
        })
        .collect()
}

fn read_artifact(art: &Artifact) -> Vec<Row> {
    let mut rows = Vec::new();
    let sources = art
        .files
        .iter()
        .position(|f| f.to_string_lossy().ends_with("-sources.jar"));
    if let Some(src) = sources {
        read_sources(&mut rows, &art.files[src], src);
    }
    for (i, f) in art.files.iter().enumerate() {
        match f.extension().and_then(|e| e.to_str()) {
            Some("jar") if !f.to_string_lossy().ends_with("-sources.jar") => {
                if let Ok(file) = std::fs::File::open(f) {
                    read_classes(&mut rows, file, i, sources.is_some());
                }
            }
            Some("aar") => {
                // an aar is a zip with the classes in classes.jar
                let inner = std::fs::File::open(f)
                    .ok()
                    .and_then(|file| zip::ZipArchive::new(file).ok())
                    .and_then(|mut z| {
                        let mut e = z.by_name("classes.jar").ok()?;
                        let mut buf = Vec::new();
                        e.read_to_end(&mut buf).ok()?;
                        Some(buf)
                    });
                if let Some(buf) = inner {
                    read_classes(&mut rows, std::io::Cursor::new(buf), i, sources.is_some());
                }
            }
            _ => {}
        }
    }
    rows
}

fn read_classes<R: Read + std::io::Seek>(rows: &mut Vec<Row>, r: R, file: usize, chain_only: bool) {
    let Ok(mut z) = zip::ZipArchive::new(r) else {
        return;
    };
    for i in 0..z.len() {
        let Ok(mut e) = z.by_index(i) else { continue };
        let n = e.name().to_string();
        if !n.ends_with(".class")
            || n.starts_with("META-INF")
            || n.ends_with("module-info.class")
            || n.ends_with("package-info.class")
        {
            continue;
        }
        let mut buf = Vec::with_capacity(e.size() as usize);
        if e.read_to_end(&mut buf).is_err() {
            continue;
        }
        if let Some(c) = classfile::parse_chain(&buf) {
            let package = c.name.rsplit_once('/').map_or("", |(p, _)| p).replace('/', ".");
            let (unknown, names) = c.competing_methods();
            for name in names {
                rows.push(Row {
                    kind: Kind::Fun, composable: false, chain_only: true, file,
                    package: package.clone(), name: if unknown { format!("?{name}") } else { name },
                    entry: None,
                });
            }
        }
        if chain_only || n.contains('$') {
            continue;
        }
        let Some(c) = classfile::parse(&buf).filter(|c| c.public) else { continue };
        let (package, simple) = c.name.rsplit_once('/').map_or(
            (String::new(), c.name.clone()), |(p, s)| (p.replace('/', "."), s.to_string()));
        if simple.ends_with("Kt") {
            // a Kotlin file facade: its static methods are the file's top-level functions
            // Kotlin mangles functions with inline-class parameters: `Text-Nvy7gAk` is `Text`
            let mut seen = HashSet::new();
            for (m, composable) in c.statics {
                let m = m.split('-').next().unwrap_or(&m).to_string();
                if m.is_empty() || !seen.insert((m.clone(), composable)) {
                    continue;
                }
                rows.push(Row {
                    kind: Kind::Fun,
                    composable,
                    chain_only: false,
                    file,
                    package: package.clone(),
                    name: m,
                    entry: None,
                });
            }
            continue;
        }
        let kind = match c.kind {
            ClassKind::Interface => Kind::Interface,
            ClassKind::Enum => Kind::Enum,
            _ => Kind::Class,
        };
        rows.push(Row {
            kind,
            composable: false,
            chain_only: false,
            file,
            package,
            name: simple,
            entry: None,
        });
    }
}

fn read_sources(rows: &mut Vec<Row>, jar: &Path, file: usize) {
    let Ok(f) = std::fs::File::open(jar) else {
        return;
    };
    let Ok(mut z) = zip::ZipArchive::new(f) else {
        return;
    };
    for i in 0..z.len() {
        let Ok(mut e) = z.by_index(i) else { continue };
        let n = e.name().to_string();
        if !(n.ends_with(".kt") || n.ends_with(".java")) {
            continue;
        }
        let mut text = String::new();
        if e.read_to_string(&mut text).is_err() {
            continue;
        }
        let syms = crate::kotlin::scan(&text);
        for d in syms.decls.iter().filter(|d| {
            d.container.is_none() && !d.has_modifier("private") && !d.has_modifier("internal")
        }) {
            rows.push(Row {
                kind: d.kind,
                composable: d.is_composable(),
                chain_only: false,
                file,
                package: syms.package.clone(),
                name: d.name.clone(),
                entry: Some(n.clone()),
            });
        }
    }
}

/// Reads `archive!/entry` (a file inside a source jar) for a read-only editor tab.
pub fn read_entry(path: &Path) -> Option<String> {
    #[cfg(test)]
    READS.with(|r| r.set(r.get() + 1));
    let s = path.to_string_lossy();
    let (archive, entry) = s.split_once("!/")?;
    let mut z = zip::ZipArchive::new(std::fs::File::open(archive).ok()?).ok()?;
    let e = z.by_name(entry).ok()?;
    // bounded: a jar may come from any repository the build names
    let mut v = Vec::new();
    e.take(MAX_ENTRY + 1).read_to_end(&mut v).ok()?;
    (v.len() as u64 <= MAX_ENTRY).then(|| String::from_utf8_lossy(&v).into_owned())
}

// Archive reads made on this thread: the e2e tests run the editor on theirs, so this counts reads
// on the UI thread (workers have their own).
#[cfg(test)]
thread_local! {
    pub(crate) static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The largest source file read out of a jar (16 MB).
pub const MAX_ENTRY: u64 = 16 << 20;

pub fn is_archive_path(path: &Path) -> bool {
    path.to_string_lossy().contains("!/")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::classfile::tests::{COMPOSABLE_SRC, TEXT_SRC, javac};
    use std::io::Write;

    fn jar(path: &Path, entries: &[(String, Vec<u8>)]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (n, b) in entries {
            z.start_file(n.as_str(), zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(b).unwrap();
        }
        z.finish().unwrap();
    }

    /// A fake Gradle home with: demo:ui (an aar, KMP root -> ui-android) that depends on demo:core
    /// (a jar with sources).
    pub fn fake_cache(home: &Path) -> bool {
        let tmp = home.join("javac");
        let Some(classes) = javac(
            &tmp,
            &[
                COMPOSABLE_SRC,
                TEXT_SRC,
                (
                    "demo/ui/Modifier.java",
                    "package demo.ui; public interface Modifier {}",
                ),
                ("demo/ui/Qaa.java", "package demo.ui; public interface Qaa {}"),
                ("demo/ui/QA\u{e9}.java", "package demo.ui; public interface QA\\u00e9 {}"),
                ("demo/ui/qZ\u{e9}.java", "package demo.ui; public interface qZ\\u00e9 {}"),
                ("demo/ui/WA\u{e9}.java", "package demo.ui; public interface WA\\u00e9 {}"),
                ("demo/ui/YA\u{e9}.java", "package demo.ui; public interface YA\\u00e9 {}"),
                ("demo/ui/R\u{e9}.java", "package demo.ui; public interface R\\u00e9 {}"),
                ("demo/ui/Knob.java", "package demo.ui; public interface Knob {}"),
                ("demo/ui/Card.java", "package demo.ui; public interface Card {}"),
            ],
        ) else {
            return false;
        };
        let c = home.join("caches/modules-2/files-2.1");
        let ui = c.join("demo.lib/ui/1.0/aaa");
        std::fs::create_dir_all(&ui).unwrap();
        std::fs::write(ui.join("ui-1.0.pom"), "<project><dependencies><dependency><groupId>demo.lib</groupId><artifactId>core</artifactId><version>2.0</version><scope>runtime</scope></dependency><dependency><groupId>junit</groupId><artifactId>junit</artifactId><scope>test</scope></dependency></dependencies></project>").unwrap();
        // the classes live in the -android variant, as an aar
        let mut inner = Vec::new();
        {
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(&mut inner));
            for (n, b) in classes.iter().filter(|(n, _)| n.starts_with("demo/")) {
                z.start_file(n.as_str(), zip::write::SimpleFileOptions::default())
                    .unwrap();
                z.write_all(b).unwrap();
            }
            z.finish().unwrap();
        }
        jar(
            &c.join("demo.lib/ui-android/1.0/bbb/ui-android-1.0.aar"),
            &[
                ("classes.jar".into(), inner),
                ("AndroidManifest.xml".into(), b"<manifest/>".to_vec()),
            ],
        );
        jar(&c.join("demo.lib/core/2.0/ccc/core-2.0-sources.jar"), &[("demo/core/Repo.kt".into(), b"package demo.core\ninterface Repo { fun load(): Int }\n@Composable\nfun CoreButton() {}\ninternal fun hidden() {}\n".to_vec()), ("demo/zed/Card.kt".into(), b"package demo.zed\nclass Card\n".to_vec())]);
        jar(&c.join("demo.lib/core/2.0/ccc/core-2.0.jar"), &[]);
        jar(&c.join("demo.lib/core/1.0/ddd/core-1.0.jar"), &[]);
        true
    }

    /// A Compose Multiplatform root with no `-android` artifact: its Android variant's dependency (in
    /// the `.module` file only) is what a preview compiles against.
    #[test]
    fn a_multiplatform_roots_android_variant_brings_its_dependencies() {
        let module = r#"{"variants":[
            {"name":"desktopRuntimeElements-published","attributes":{"org.gradle.usage":"java-runtime","org.jetbrains.kotlin.platform.type":"jvm"},
             "available-at":{"group":"demo.kmp","module":"runtime-desktop","version":"1.0"}},
            {"name":"debugRuntimeElements-published","attributes":{"org.gradle.usage":"java-runtime","org.jetbrains.kotlin.platform.type":"androidJvm"},
             "dependencies":[{"group":"demo.debug","module":"runtime","version":{"requires":"9"}}]},
            {"name":"releaseApiElements-published","attributes":{"org.gradle.usage":"java-api","org.jetbrains.kotlin.platform.type":"androidJvm"},
             "dependencies":[{"group":"demo.api","module":"runtime","version":{"requires":"9"}}]},
            {"name":"releaseRuntimeElements-published","attributes":{"org.gradle.usage":"java-runtime","org.jetbrains.kotlin.platform.type":"androidJvm"},
             "dependencies":[{"group":"demo.androidx","module":"runtime","version":{"requires":"1.2"}},{"group":"demo.any","module":"x"}]}
        ]}"#;
        let c = |g: &str, a: &str, v: Option<&str>| (g.to_string(), a.to_string(), v.map(String::from));
        assert_eq!(
            module_android_deps(module),
            [c("demo.androidx", "runtime", Some("1.2")), c("demo.any", "x", None)],
            "the Android release runtime variant, not the desktop, debug or api one"
        );
        let jvm_only = r#"{"variants":[{"name":"jvmRuntimeElements-published","attributes":{"org.gradle.usage":"java-runtime","org.jetbrains.kotlin.platform.type":"jvm"},
            "available-at":{"group":"demo.kmp","module":"lib-jvm","version":"2.0"}}]}"#;
        assert_eq!(module_android_deps(jvm_only), [c("demo.kmp", "lib-jvm", Some("2.0"))], "else the JVM one, where its code is");
        assert!(module_android_deps("not json").is_empty());

        let home = std::env::temp_dir().join(format!("droid-lite-gradle-kmp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let put = |rel: &str, text: &str| {
            let p = home.join("caches/modules-2/files-2.1").join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
            p
        };
        put("demo.kmp/runtime/1.0/h1/runtime-1.0.pom", "<project></project>");
        put("demo.kmp/runtime/1.0/h2/runtime-1.0.module", module);
        let code = put("demo.androidx/runtime/1.2/h3/runtime-1.2.jar", "jar");
        // a root with only its -metadata jar (common declarations): its code is in the -jvm variant
        put("demo.kmp/coll/0.4/h4/coll-0.4.pom", "<project></project>");
        put("demo.kmp/coll/0.4/h5/coll-metadata-0.4.jar", "klib metadata");
        let coll = put("demo.kmp/coll-jvm/0.4/h6/coll-jvm-0.4.jar", "jar");
        let root = home.join("project");
        std::fs::create_dir_all(root.join("gradle")).unwrap();
        std::fs::write(root.join("gradle/libs.versions.toml"), "[libraries]\nruntime = { module = \"demo.kmp:runtime\", version = \"1.0\" }\ncoll = { module = \"demo.kmp:coll\", version = \"0.4\" }\n").unwrap();
        let _guard = crate::app::test_lock();
        // SAFETY: only these tests read DROID_LITE_GRADLE_HOME, and they run under the e2e lock.
        unsafe { std::env::set_var("DROID_LITE_GRADLE_HOME", &home) };
        let archives = class_archives(&root, &[]);
        unsafe { std::env::remove_var("DROID_LITE_GRADLE_HOME") };
        assert!(archives.contains(&code) && archives.contains(&coll), "{archives:?}");
        std::fs::remove_dir_all(&home).ok();
    }

    /// The class files for `direct` (`name:version` of group `demo.v`), from a Gradle cache with a
    /// pom and a jar (`name:version*`: no jar) for each of `cached`, the dependencies in its pom.
    fn archives_of(test: &str, direct: &[&str], cached: &[(&str, &[&str])]) -> Vec<String> {
        let home = std::env::temp_dir().join(format!("droid-lite-gradle-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for (lib, deps) in cached {
            let (name, version) = lib.trim_end_matches('*').split_once(':').unwrap();
            let d = home.join("caches/modules-2/files-2.1/demo.v").join(name).join(version).join("h");
            std::fs::create_dir_all(&d).unwrap();
            let deps: String = deps
                .iter()
                .map(|d| d.split_once(':').unwrap())
                .map(|(n, v)| format!("<dependency><groupId>demo.v</groupId><artifactId>{n}</artifactId><version>{v}</version></dependency>"))
                .collect();
            std::fs::write(d.join(format!("{name}-{version}.pom")), format!("<project>{deps}</project>")).unwrap();
            if !lib.ends_with('*') {
                std::fs::write(d.join(format!("{name}-{version}.jar")), "jar").unwrap();
            }
        }
        let root = home.join("project");
        std::fs::create_dir_all(&root).unwrap();
        let script = root.join("build.gradle.kts");
        std::fs::write(&script, direct.iter().map(|d| format!("api(\"demo.v:{d}\")\n")).collect::<String>()).unwrap();
        let _guard = crate::app::test_lock();
        // SAFETY: only these tests read DROID_LITE_GRADLE_HOME, and they run under the e2e lock.
        unsafe { std::env::set_var("DROID_LITE_GRADLE_HOME", &home) };
        let found = class_archives(&root, &[script]);
        unsafe { std::env::remove_var("DROID_LITE_GRADLE_HOME") };
        std::fs::remove_dir_all(&home).ok();
        let mut names: Vec<String> = found.iter().map(|f| f.file_name().unwrap().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[test]
    fn a_higher_version_brings_its_own_dependencies() {
        for (test, pinned) in [("higher", "b:2.0"), ("pinned", "b:[2.0]")] {
            let cached: [(&str, &[&str]); 6] =
                [("a:1.0", &["b:1.0"]), ("a:2.0", &[pinned, "new:1.0"]), ("b:1.0", &[]), ("b:2.0", &[]), ("new:1.0", &[]), ("c:1.0", &["a:2.0"])];
            assert_eq!(archives_of(test, &["a:1.0", "c:1.0"], &cached), ["a-2.0.jar", "b-2.0.jar", "c-1.0.jar", "new-1.0.jar"]);
        }
    }

    /// `b:1.5` is not cached, or only its pom: not the newest `b:3.0` (another project's), but the next
    /// one, `b:2.0`.
    #[test]
    fn a_version_that_is_not_cached_gives_the_next_higher_one() {
        let cached: [(&str, &[&str]); 6] =
            [("b:1.5*", &[]), ("b:1.0", &[]), ("b:2.0", &[]), ("b:3.0", &[]), ("c:1.0", &["b:1.5"]), ("d:1.0", &["b:2.0"])];
        for cached in [&cached[..], &cached[1..]] {
            assert_eq!(archives_of("next", &["b:1.0", "c:1.0", "d:1.0"], cached), ["b-2.0.jar", "c-1.0.jar", "d-1.0.jar"]);
            assert_eq!(archives_of("next-only", &["b:1.0", "c:1.0"], cached), ["b-2.0.jar", "c-1.0.jar"]);
        }
        for open in ["b:1.+", "b:+", "b:latest.release", "b:[1.0,2.5)", "b:4f2a9c1"] {
            assert_eq!(archives_of("open", &[open], &cached), ["b-3.0.jar"], "{open}: the newest, as it says no version");
        }
    }

    /// `a` and `b` need each other, higher each time, and at the end in versions that are not cached.
    #[test]
    fn a_circle_of_dependencies_ends_at_the_highest_versions() {
        let cached: [(&str, &[&str]); 4] =
            [("a:1.0", &["b:1.0"]), ("b:1.0", &["a:2.0"]), ("a:2.0", &["b:2.0", "b:9.0"]), ("b:2.0", &["a:9.0", "gone:1.0"])];
        assert_eq!(archives_of("circle", &["a:1.0"], &cached), ["a-2.0.jar", "b-2.0.jar"]);
    }

    #[test]
    fn indexes_dependencies_from_the_gradle_cache() {
        let home = std::env::temp_dir().join(format!("droid-lite-gradle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        if !fake_cache(&home) {
            eprintln!("no javac: skipped");
            return;
        }
        let root = home.join("project");
        std::fs::create_dir_all(root.join("gradle")).unwrap();
        std::fs::write(root.join("gradle/libs.versions.toml"), "[versions]\nui = \"1.0\"\n[libraries]\ndemo-ui = { module = \"demo.lib:ui\", version.ref = \"ui\" }\n").unwrap();
        // SAFETY: only this test reads DROID_LITE_GRADLE_HOME, and it runs under the e2e lock.
        let _guard = crate::app::test_lock();
        unsafe { std::env::set_var("DROID_LITE_GRADLE_HOME", &home) };
        let libs = index(&root, &[]);
        unsafe { std::env::remove_var("DROID_LITE_GRADLE_HOME") };
        assert_eq!(
            libs.artifacts, 2,
            "ui (through ui-android) and core from its pom; junit is test scope"
        );
        let text = libs.named("Text").next().expect("Text from TextKt");
        assert!(text.composable && text.kind == Kind::Fun && text.qualified() == "demo.ui.Text");
        assert_eq!(libs.named("Modifier").next().unwrap().kind, Kind::Interface);
        assert!(libs.named("helper").next().is_some_and(|h| !h.composable));
        let repo = libs.named("Repo").next().unwrap();
        assert!(
            repo.artifact.ends_with(":2.0"),
            "the pom's version, not 1.0: {}",
            repo.artifact
        );
        assert!(
            read_entry(&repo.source_path().unwrap())
                .unwrap()
                .contains("interface Repo")
        );
        assert!(libs.named("CoreButton").next().unwrap().composable);
        assert!(libs.named("hidden").next().is_none());
        std::fs::remove_dir_all(&home).ok();
    }

    /// A multiplatform root (`x`, its pom names `x-android`) and its -android variant asked again are
    /// one library: one entry, its names not ambiguous, the higher version kept. Another library with
    /// the same name still makes it ambiguous.
    #[test]
    fn a_root_and_its_android_variant_are_one_library() {
        let home = std::env::temp_dir().join(format!("droid-lite-gradle-variant-{}", std::process::id()));
        let c = home.join("caches/modules-2/files-2.1");
        let lib = |group: &str, name: &str, version: &str, deps: &str, kt: Option<&str>| {
            let d = c.join(group).join(name).join(version).join("h");
            std::fs::create_dir_all(&d).unwrap();
            let dep = |n: &str| format!("<dependency><groupId>demo.x</groupId><artifactId>{n}</artifactId><version>{version}</version></dependency>");
            let deps: String = deps.split_whitespace().map(dep).collect();
            std::fs::write(d.join(format!("{name}-{version}.pom")), format!("<project><dependencies>{deps}</dependencies></project>")).unwrap();
            if let Some(kt) = kt {
                jar(&d.join(format!("{name}-{version}.jar")), &[]);
                jar(&d.join(format!("{name}-{version}-sources.jar")), &[("demo/x/Steps.kt".into(), kt.as_bytes().to_vec())]);
            }
        };
        let step = Some("package demo.x\nfun step() {}\n");
        let run = |deps: &str| {
            let root = home.join("project");
            std::fs::create_dir_all(root.join("gradle")).unwrap();
            std::fs::write(root.join("gradle/libs.versions.toml"), format!("[libraries]\n{deps}")).unwrap();
            let _guard = crate::app::test_lock();
            // SAFETY: only these tests read DROID_LITE_GRADLE_HOME, and they run under the e2e lock.
            unsafe { std::env::set_var("DROID_LITE_GRADLE_HOME", &home) };
            let libs = index(&root, &[]);
            unsafe { std::env::remove_var("DROID_LITE_GRADLE_HOME") };
            libs
        };
        let _ = std::fs::remove_dir_all(&home);
        lib("demo.x", "x", "1.0", "x-android", None);
        lib("demo.x", "x-android", "1.0", "", step);
        lib("demo.x", "x-android", "2.0", "", step);
        lib("demo.other", "other", "1.0", "", step);
        let x = "x = { module = \"demo.x:x\", version = \"1.0\" }\n";
        let libs = run(x);
        assert_eq!((libs.artifacts, libs.ambiguous("demo.x.step")), (1, false), "the root's pom names its variant");
        let libs = run(&format!("{x}xa = {{ module = \"demo.x:x-android\", version = \"2.0\" }}\n"));
        assert_eq!((libs.artifacts, libs.ambiguous("demo.x.step")), (1, false), "asked again, higher");
        assert!(libs.named("step").next().unwrap().artifact.ends_with("x-android:2.0"));
        // a higher version with only its sources cached: its names for the index, the lower one's class files for a preview
        let d = c.join("demo.x/x-android/3.0/h");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("x-android-3.0.pom"), "<project></project>").unwrap();
        let jump = "package demo.x\nfun step() {}\nfun jump() {}\n";
        jar(&d.join("x-android-3.0-sources.jar"), &[("demo/x/Steps.kt".into(), jump.as_bytes().to_vec())]);
        let xa3 = format!("{x}xa = {{ module = \"demo.x:x-android\", version = \"3.0\" }}\n");
        let libs = run(&xa3);
        assert_eq!((libs.artifacts, libs.ambiguous("demo.x.step")), (1, false));
        assert!(libs.named("jump").next().is_some_and(|j| j.artifact.ends_with("x-android:3.0")), "the highest version's names");
        let guard = crate::app::test_lock();
        // SAFETY: only these tests read DROID_LITE_GRADLE_HOME, and they run under the e2e lock.
        unsafe { std::env::set_var("DROID_LITE_GRADLE_HOME", &home) };
        let archives = class_archives(&home.join("project"), &[]);
        unsafe { std::env::remove_var("DROID_LITE_GRADLE_HOME") };
        drop(guard);
        assert!(archives.iter().any(|f| f.ends_with("x-android-1.0.jar")), "a preview keeps the class files: {archives:?}");
        // a version with only its javadoc cached is no code: the index keeps a version that has names
        let d = c.join("demo.x/x-android/4.0/h");
        std::fs::create_dir_all(&d).unwrap();
        let y = "<dependency><groupId>demo.x</groupId><artifactId>y</artifactId><version>4.0</version></dependency>";
        std::fs::write(d.join("x-android-4.0.pom"), format!("<project><dependencies>{y}</dependencies></project>")).unwrap();
        jar(&d.join("x-android-4.0-javadoc.jar"), &[("index.html".into(), b"<html/>".to_vec())]);
        lib("demo.x", "y", "4.0", "", Some("package demo.y\nfun yonder() {}\n"));
        let libs = run(&format!("{x}xa = {{ module = \"demo.x:x-android\", version = \"4.0\" }}\n"));
        assert!(libs.named("step").next().is_some_and(|s| s.artifact.ends_with("x-android:3.0")), "the next cached version with names");
        assert!(libs.named("yonder").next().is_some(), "what the wanted version's pom depends on");
        assert!(!libs.ambiguous("demo.x.step"));
        let libs = run(&format!("{x}other = {{ module = \"demo.other:other\", version = \"1.0\" }}\n"));
        assert_eq!((libs.artifacts, libs.ambiguous("demo.x.step")), (2, true), "another library: still ambiguous");
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn symbols_are_cached_on_disk_until_the_artifact_changes() {
        let home = std::env::temp_dir().join(format!("droid-lite-libcache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        if !fake_cache(&home) {
            eprintln!("no javac: skipped");
            return;
        }
        let root = home.join("project");
        std::fs::create_dir_all(root.join("gradle")).unwrap();
        std::fs::write(
            root.join("gradle/libs.versions.toml"),
            "[libraries]\ndemo-ui = { module = \"demo.lib:ui\", version = \"1.0\" }\n",
        )
        .unwrap();
        let cache = home.join("cache");
        let _guard = crate::app::test_lock();
        // SAFETY: only these tests read the variables, and they run under the e2e lock.
        unsafe {
            std::env::set_var("DROID_LITE_GRADLE_HOME", &home);
            std::env::set_var("DROID_LITE_CACHE_DIR", &cache);
        }
        let names = |l: &Libraries| {
            let mut v: Vec<String> = l.syms.iter().map(|s| s.qualified()).collect();
            v.sort();
            v
        };
        let first = index(&root, &[]);
        let files: Vec<PathBuf> = std::fs::read_dir(cache.join("libs"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(files.len(), 2, "one cache file per artifact: {files:?}");
        // a cached artifact is not read again: change its cache file and the change shows
        let core = files
            .iter()
            .find(|f| std::fs::read_to_string(f).unwrap().contains("CoreButton"))
            .unwrap();
        let text = std::fs::read_to_string(core).unwrap();
        std::fs::write(core, text.replace("CoreButton", "CachedButton")).unwrap();
        let second = index(&root, &[]);
        assert!(
            second.named("CachedButton").next().is_some(),
            "read from the cache"
        );
        assert_eq!(second.syms.len(), first.syms.len());
        let src = second.named("CachedButton").next().unwrap();
        assert!(
            src.composable
                && src
                    .source_path()
                    .unwrap()
                    .to_string_lossy()
                    .contains("core-2.0-sources.jar!/demo/core/Repo.kt")
        );
        // a damaged cache file is read again from the jar
        std::fs::write(core, &text[..text.len() / 2]).unwrap();
        let third = index(&root, &[]);
        assert_eq!(names(&third), names(&first));
        // a changed jar (other size) does not use the old cache
        std::fs::write(core, text.replace("CoreButton", "CachedButton")).unwrap();
        let jar =
            home.join("caches/modules-2/files-2.1/demo.lib/core/2.0/ccc/core-2.0-sources.jar");
        let mut bytes = std::fs::read(&jar).unwrap();
        bytes.extend_from_slice(&[0; 7]);
        std::fs::write(&jar, bytes).unwrap();
        let fourth = index(&root, &[]);
        assert!(fourth.named("CachedButton").next().is_none());
        assert!(fourth.named("CoreButton").next().is_some());
        unsafe {
            std::env::remove_var("DROID_LITE_GRADLE_HOME");
            std::env::remove_var("DROID_LITE_CACHE_DIR");
        }
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn cache_rows_round_trip() {
        let rows = vec![
            Row {
                kind: Kind::Fun,
                composable: true,
                chain_only: false,
                file: 1,
                package: "a.b".into(),
                name: "Text".into(),
                entry: None,
            },
            Row {
                kind: Kind::TypeAlias,
                composable: false,
                chain_only: false,
                file: 0,
                package: String::new(),
                name: "T".into(),
                entry: Some("a/T.kt".into()),
            },
        ];
        let text = write_cache(&rows, "key").unwrap();
        assert_eq!(parse_cache(&text, "key", 2), Some(rows));
        assert_eq!(
            parse_cache(&text, "other", 2),
            None,
            "another artifact's file"
        );
        assert_eq!(
            parse_cache(&text, "key", 1),
            None,
            "file index out of range"
        );
        assert_eq!(
            parse_cache("key\n4\t0\t0\ta\tb\t", "key", 1),
            None,
            "cut short"
        );
        let tab = Row {
            kind: Kind::Fun,
            composable: false,
            chain_only: false,
            file: 0,
            package: "a".into(),
            name: "x\ty".into(),
            entry: None,
        };
        assert_eq!(write_cache(&[tab], "key"), None);
    }

    #[test]
    fn versions_and_poms() {
        let mut v = vec!["1.9.0", "1.10.0", "1.10.0-RC2", "1.10.0-RC", "1.10.0-beta01", "1.10.0-alpha.14", "1.10.0-alpha.9", "1.2"];
        v.sort_by_key(|x| version_key(x));
        assert_eq!(v, vec!["1.2", "1.9.0", "1.10.0-alpha.9", "1.10.0-alpha.14", "1.10.0-beta01", "1.10.0-RC", "1.10.0-RC2", "1.10.0"]);
        assert!(version_key("1.9.0-1.0.9") < version_key("1.9.0-1.0.13"), "KSP");
        assert_eq!(version_key("33.0.0-android"), version_key("33.0.0-jre"));
        let deps = pom_deps(
            "<dependency><groupId>a</groupId><artifactId>b</artifactId><version>${x}</version></dependency><dependency><groupId>c</groupId><artifactId>d</artifactId><optional>true</optional></dependency>",
        );
        assert_eq!(deps, vec![("a".to_string(), "b".to_string(), None)]);
        for (version, read) in [("[1.12.0]", Some("1.12.0")), ("1.2", Some("1.2")), ("[1.0,2.0]", None), ("[1.0,2.0)", None), ("[1.0,)", None), ("(,1.0]", None)] {
            let pom = format!("<dependency><groupId>a</groupId><artifactId>b</artifactId><version>{version}</version></dependency>");
            assert_eq!(pom_deps(&pom)[0].2.as_deref(), read, "{version}");
        }
    }
}
