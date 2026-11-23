//! Resolves AGP manifest-merger decisions against the generated XML.

use crate::project::Project;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

const ANDROID: &str = "http://schemas.android.com/apk/res/android";
const TOOLS: &str = "http://schemas.android.com/tools";
const NAME: &str = "AndroidManifest.xml";

type Position = (u32, u32);

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Kind {
    Own,
    Module,
    Library,
    Generated,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Source {
    pub path: Arc<Path>,
    pub position: Option<Position>,
    pub kind: Kind,
    pub library: Option<Arc<str>>,
    /// A source file outside the project root that has no counterpart inside it.
    pub outside: bool,
}

pub struct Span {
    pub range: Range<usize>,
    pub sources: Arc<[Source]>,
}

pub struct Manifest {
    pub xml: String,
    pub spans: Vec<Span>,
    pub sources: Vec<Source>,
    lines: Vec<usize>,
    pub longest_line: usize,
}

impl Manifest {
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    pub fn line_of(&self, byte: usize) -> usize {
        self.lines.partition_point(|&start| start <= byte) - 1
    }

    pub fn line_range(&self, row: usize) -> Range<usize> {
        let start = self.lines[row];
        let mut end = self
            .lines
            .get(row + 1)
            .map_or(self.xml.len(), |next| next - 1);
        if end > start && self.xml.as_bytes()[end - 1] == b'\r' {
            end -= 1;
        }
        start..end
    }

    pub fn spans_in(&self, range: &Range<usize>) -> impl Iterator<Item = &Span> {
        let first = self
            .spans
            .partition_point(|span| span.range.end <= range.start);
        self.spans[first..]
            .iter()
            .take_while(|span| span.range.start < range.end)
    }

    pub fn link_at(&self, byte: usize) -> Option<&Span> {
        self.spans
            .get(self.spans.partition_point(|span| span.range.end <= byte))
            .filter(|span| span.range.contains(&byte))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unavailable {
    Missing,
    Stale,
    Invalid,
}

pub struct Snapshot {
    pub result: Result<Manifest, Unavailable>,
    inputs: Arc<HashMap<PathBuf, Option<SystemTime>>>,
    /// The merged XML and report of every build the view was resolved through.
    artifacts: Arc<Vec<PathBuf>>,
    outside: Arc<HashMap<PathBuf, Option<SystemTime>>>,
    /// Every input was read (a Stale result that returned early did not read them all).
    pub(crate) complete: bool,
    /// Hashes of the build scripts as this load saw them (a changed one is not recorded).
    scripts: ScriptHashes,
}

/// For one contributor file: the parent tag of the element that starts at a position.
type ParentTags = Arc<HashMap<Position, Arc<str>>>;

/// Content hashes, by path, of module build scripts and of dependency outputs (by merged XML).
pub type ScriptHashes = HashMap<PathBuf, u64>;

/// The freshness data of a snapshot, cheap to move to a worker thread.
#[derive(Clone)]
pub struct Checker {
    inputs: Arc<HashMap<PathBuf, Option<SystemTime>>>,
    artifacts: Arc<Vec<PathBuf>>,
    outside: Arc<HashMap<PathBuf, Option<SystemTime>>>,
}

impl Checker {
    /// Whether a link into `path` is still valid: the file (an `archive!/entry` is checked as its
    /// archive) and every build artifact the view was resolved through have their load-time mtime.
    /// It reads file metadata, so it belongs on a worker.
    pub fn is_current(&self, path: &Path) -> bool {
        let text = path.to_string_lossy();
        let file = text
            .split_once("!/")
            .map_or(path, |(archive, _)| Path::new(archive));
        let same = |path: &Path| {
            self.inputs
                .get(path)
                .is_none_or(|old| modified(path) == *old)
        };
        let outside_same = self
            .outside
            .get(file)
            .is_none_or(|old| modified(file) == *old);
        same(file) && outside_same && self.artifacts.iter().all(|artifact| same(artifact))
    }
}

impl Snapshot {
    #[cfg(test)]
    pub fn load(project: &Project, module: &Path, variant: &str) -> Self {
        Self::load_unless(project, module, variant, &AtomicBool::new(false))
    }

    /// Like [`Snapshot::load`], and stops with `Invalid` soon after `cancel` is set.
    #[cfg(test)]
    pub fn load_unless(
        project: &Project,
        module: &Path,
        variant: &str,
        cancel: &AtomicBool,
    ) -> Self {
        Self::load_with(project, module, variant, cancel, &ScriptHashes::new())
    }

    /// Like [`Snapshot::load_unless`]. `baseline` holds the hashes seen by earlier loads: a
    /// script newer than the merge whose content differs from its baseline makes the merge
    /// stale, as does a newer script with no baseline that may set the manifest source; one with
    /// the same content is only a touched file. A dependency's outputs newer than the merge are
    /// only a rerun task when their content matches their baseline.
    pub fn load_with(
        project: &Project,
        module: &Path,
        variant: &str,
        cancel: &AtomicBool,
        baseline: &ScriptHashes,
    ) -> Self {
        let mut build = Build::new(module, variant);
        let mut resolver = Resolver {
            project,
            owner: module,
            inputs: HashMap::new(),
            documents: HashMap::new(),
            identities: Default::default(),
            outside_inputs: HashMap::new(),
            latest_inputs: HashMap::new(),
            sources: BTreeMap::new(),
            depth: 0,
            too_deep: false,
            missing_newest: None,
            partial: false,
            source_texts: Default::default(),
            parent_tags: Default::default(),
            artifacts: Vec::new(),
            baseline,
            script_hashes: ScriptHashes::new(),
            outputs: HashMap::new(),
            cancel,
        };
        if resolver.stamp(&build.xml).is_none() {
            for xml in build.library_xml_candidates() {
                if resolver.stamp(&xml).is_some() {
                    build.xml = xml;
                    break;
                }
            }
        }
        let result = resolver
            .load(&build, module, variant)
            .and_then(|_| {
                if resolver.too_deep || cancel.load(Ordering::Relaxed) {
                    return Err(Unavailable::Invalid);
                }
                let identity = resolver.identity(&build.xml);
                resolver
                    .documents
                    .remove(&identity)
                    .ok_or(Unavailable::Invalid)
            })
            .map(|mut manifest| {
                manifest.sources = resolver.sources.into_values().collect();
                manifest
            });
        let result_kind = result.as_ref().map(|_| ()).map_err(|e| *e);
        Self {
            result,
            inputs: Arc::new(resolver.inputs),
            artifacts: Arc::new(resolver.artifacts),
            outside: Arc::new(resolver.outside_inputs),
            scripts: resolver.script_hashes,
            complete: !resolver.partial && matches!(result_kind, Ok(()) | Err(Unavailable::Stale)),
        }
    }

    /// The inputs, to hand to a worker that runs [`inputs_changed`] (it reads every file's metadata).
    pub fn watch(&self) -> Arc<HashMap<PathBuf, Option<SystemTime>>> {
        self.inputs.clone()
    }

    pub fn checker(&self) -> Checker {
        Checker {
            inputs: self.inputs.clone(),
            artifacts: self.artifacts.clone(),
            outside: self.outside.clone(),
        }
    }

    /// Whether the inputs are all known: loaded, or stale only after everything was read.
    pub fn complete(&self) -> bool {
        self.complete
    }

    /// The build scripts as this load saw them.
    pub fn script_hashes(&self) -> &ScriptHashes {
        &self.scripts
    }

    /// Whether Save may write this file: an input of the merge that is not a build script.
    pub fn writes(&self, path: &Path) -> bool {
        self.uses(path)
            && !path
                .file_name()
                .is_some_and(|n| n == "build.gradle" || n == "build.gradle.kts")
    }

    pub fn uses(&self, path: &Path) -> bool {
        self.inputs.contains_key(path)
    }
}

pub fn inputs_changed(inputs: &HashMap<PathBuf, Option<SystemTime>>) -> bool {
    inputs.iter().any(|(path, old)| modified(path) != *old)
}

/// A manifest the editor must not change: a library or archive entry, a generated file under a
/// `build` folder, or any file that resolves (through symlinks too) outside the project.
pub fn protected(root: Option<&Path>, path: &Path) -> bool {
    // AGP's own outputs, whatever their name (`tempAndroidManifest123.xml`).
    let parts: Vec<_> = path.components().map(|c| c.as_os_str()).collect();
    if parts.windows(2).any(|w| {
        w[0] == "build"
            && ["intermediates", "generated", "outputs", "tmp"]
                .iter()
                .any(|d| w[1] == *d)
    }) {
        return true;
    }
    if crate::libs::is_archive_path(path) {
        return path.file_name().is_some_and(|name| name == NAME);
    }
    // Only a manifest, or a link (it may point at one), needs the costly path resolution below.
    if path.file_name().is_none_or(|name| name != NAME)
        && !fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
    {
        return false;
    }
    // Resolve the final link, or for a file that is not there the parent and the name. A link
    // that leads nowhere can still be created through, so it counts as protected. The target
    // decides what the file is: an alias with another name is the same manifest.
    let canonical = match fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(_) if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) => {
            return path.file_name().is_some_and(|name| name == NAME);
        }
        Err(_) => match (
            path.parent().and_then(|p| fs::canonicalize(p).ok()),
            path.file_name(),
        ) {
            (Some(parent), Some(name)) => parent.join(name),
            _ => return path.file_name().is_some_and(|name| name == NAME),
        },
    };
    let named = |p: &Path| p.file_name().is_some_and(|name| name == NAME);
    if !named(path) && !named(&canonical) {
        return false;
    }
    if gradle_cache(path) || gradle_cache(&canonical) {
        return true;
    }
    let Some(root) = root else { return false };
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    canonical.strip_prefix(&root).map_or(true, |relative| {
        relative.components().any(|c| c.as_os_str() == "build")
    })
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

struct Build {
    xml: PathBuf,
    report: PathBuf,
}

impl Build {
    fn new(module: &Path, variant: &str) -> Self {
        let mut letters = variant.chars();
        let capitalized = letters
            .next()
            .into_iter()
            .flat_map(char::to_uppercase)
            .chain(letters)
            .collect::<String>();
        Self {
            xml: module.join(format!(
                "build/intermediates/merged_manifest/{variant}/process{capitalized}MainManifest/{NAME}"
            )),
            report: report_path(&module.join("build"), variant),
        }
    }

    fn library_xml_candidates(&self) -> [PathBuf; 2] {
        let task = self.xml.parent().unwrap();
        let variant = task.parent().unwrap();
        let name = task
            .file_name()
            .unwrap()
            .to_string_lossy()
            .replace("MainManifest", "Manifest");
        [variant.join(name).join(NAME), variant.join(NAME)]
    }

    /// Library tasks can use process<Variant>Manifest and omit the task directory on older AGP.
    fn intermediate(path: &Path) -> Option<(Self, &Path, &str)> {
        let mut dir = path.parent()?;
        if dir.file_name()?.to_str()?.starts_with("process") {
            dir = dir.parent()?;
        }
        let variant = dir.file_name()?.to_str()?;
        let artifact = dir.parent()?;
        if !matches!(
            artifact.file_name()?.to_str()?,
            "merged_manifest" | "merged_manifests"
        ) || artifact.parent()?.file_name()? != "intermediates"
        {
            return None;
        }
        let build = artifact.parent()?.parent()?;
        Some((
            Self {
                xml: path.to_path_buf(),
                report: report_path(build, variant),
            },
            build.parent()?,
            variant,
        ))
    }
}

/// AGP names the report after the variant's base name, with dashes between flavors and build type
/// (`free-debug`). The task directory keeps the camel-case name (`freeDebug`).
fn report_path(build: &Path, variant: &str) -> PathBuf {
    let logs = build.join("outputs/logs");
    let exact = logs.join(format!("manifest-merger-{variant}-report.txt"));
    if exact.exists() {
        return exact;
    }
    let wanted = variant.to_ascii_lowercase();
    fs::read_dir(&logs)
        .into_iter()
        .flatten()
        .flatten()
        .find(|entry| {
            let name = entry.file_name();
            name.to_str()
                .and_then(|n| {
                    n.strip_prefix("manifest-merger-")?
                        .strip_suffix("-report.txt")
                })
                .is_some_and(|base| base.replace('-', "").to_ascii_lowercase() == wanted)
        })
        .map_or(exact, |entry| entry.path())
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Added,
    Merged,
    Injected,
    Other,
}

/// Where one repeated element stands in its source XML.
struct Occurrence {
    start: Position,
    end: Position,
    attrs: HashMap<String, Position>,
}

#[derive(Clone)]
struct Decision {
    action: Action,
    path: Arc<Path>,
    label: Option<Arc<str>>,
    start: Option<Position>,
    end: Option<Position>,
    outside: bool,
}

impl Decision {
    fn contains(&self, other: &Self) -> bool {
        self.path == other.path
            && matches!((self.start, self.end, other.start), (Some(start), Some(end), Some(at)) if start <= at && at <= end)
    }

    fn parse(action: Action, origin: &str, module: &Path) -> Option<Self> {
        let mut origin = origin.trim();
        let label = if let Some((label, rest)) =
            origin.strip_prefix('[').and_then(|s| s.split_once("] "))
        {
            origin = rest;
            Some(Arc::from(label))
        } else {
            None
        };
        let origin = origin
            .split_once(" reason: ")
            .map_or(origin, |(path, _)| path);
        // The location suffix follows the filename. A space or colon in a directory stays in the path.
        let end_of_file = [".xml", ".aar"]
            .into_iter()
            .filter_map(|ext| origin.rfind(ext).map(|i| i + ext.len()))
            .max()?;
        let (path, suffix) = origin.split_at(end_of_file);
        let mut positions = suffix.strip_prefix(':').unwrap_or_default().splitn(2, '-');
        let first = positions.next().unwrap_or_default();
        let start = position(first).filter(|(line, _)| *line > 0);
        let end = positions
            .next()
            .and_then(|last| {
                if first.contains(':') && !last.contains(':') {
                    Some((start?.0, last.parse().ok()?))
                } else {
                    position(last)
                }
            })
            .or(start);
        let path = Path::new(path);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            module.join(path)
        };
        Some(Self {
            action,
            path: path.into(),
            label,
            start,
            end,
            outside: false,
        })
    }
}

fn position(s: &str) -> Option<Position> {
    let (line, column) = s.split_once(':').unwrap_or((s, "1"));
    Some((line.parse().ok()?, column.parse::<u32>().ok()?.max(1)))
}

#[derive(Default)]
struct NodeDecisions {
    element: Vec<Decision>,
    attributes: HashMap<String, Vec<Decision>>,
}

type Report = HashMap<String, NodeDecisions>;

fn parse_report(text: &str, module: &Path) -> Report {
    let mut report = Report::new();
    let mut element: Option<&str> = None;
    let mut attribute: Option<&str> = None;
    for line in text.lines() {
        let entry = line.trim();
        if entry.is_empty() || entry.starts_with("--") {
            continue;
        }
        let indented = line.starts_with(char::is_whitespace);
        // A decision starts with its action in capitals. A node key may contain " from ".
        let decision = entry.split_once(" from ").filter(|(action, _)| {
            !action.is_empty() && action.chars().all(|c| c.is_ascii_uppercase() || c == '_')
        });
        if let Some((action, origin)) = decision {
            let action = match action {
                "ADDED" => Action::Added,
                "MERGED" => Action::Merged,
                "INJECTED" => Action::Injected,
                _ => Action::Other,
            };
            if let Some(key) = element
                && let Some(decision) = Decision::parse(action, origin, module)
            {
                let node = report.entry(key.to_owned()).or_default();
                if let Some(name) = attribute.filter(|_| indented) {
                    node.attributes
                        .entry(name.to_owned())
                        .or_default()
                        .push(decision);
                } else {
                    node.element.push(decision);
                }
            }
        } else if !indented {
            element = Some(entry);
            attribute = None;
        } else {
            attribute = Some(entry);
        }
    }
    report
}

struct Resolver<'a> {
    project: &'a Project,
    owner: &'a Path,
    inputs: HashMap<PathBuf, Option<SystemTime>>,
    /// Merged documents by canonical identity, so two spellings of one file share a document.
    documents: HashMap<PathBuf, Manifest>,
    identities: std::cell::RefCell<HashMap<PathBuf, PathBuf>>,
    /// Files that outside records open: checked per link, never for the whole view.
    outside_inputs: HashMap<PathBuf, Option<SystemTime>>,
    latest_inputs: HashMap<PathBuf, Option<SystemTime>>,
    sources: BTreeMap<(Kind, Arc<Path>), Source>,
    depth: usize,
    too_deep: bool,
    /// Newest source time of a dependency whose outputs were missing, for its parent.
    missing_newest: Option<SystemTime>,
    /// A Stale result left before the remaining inputs were visited.
    partial: bool,
    /// Text of contributor manifests read to tell apart repeated elements (cached per load).
    source_texts: std::cell::RefCell<HashMap<PathBuf, Option<Arc<str>>>>,
    /// For each contributor file: the parent tag of the element that starts at a position.
    parent_tags: std::cell::RefCell<HashMap<PathBuf, Option<ParentTags>>>,
    artifacts: Vec<PathBuf>,
    cancel: &'a AtomicBool,
    baseline: &'a ScriptHashes,
    script_hashes: ScriptHashes,
    /// For each loaded build (by its merged XML): the time and content hash of its outputs.
    outputs: HashMap<PathBuf, (SystemTime, u64)>,
}

/// Whether a build script may set where the manifest comes from: it mentions source sets or a
/// manifest setting in any spelling (`srcFile`, `manifest { }`, ...).
fn configures_manifest(script: &str) -> bool {
    [
        "srcFile",
        "sourceSets",
        "manifest.",
        "manifest {",
        "manifest(",
    ]
    .iter()
    .any(|needle| script.contains(needle))
}

/// A content hash of a text, stable across runs (stored in the project's settings).
fn content_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Dependency reports nest one level per module. A longer chain is not a real project.
const MAX_DEPTH: usize = 128;

impl Resolver<'_> {
    /// The canonical form of a path (cached): the identity of an artifact however it is spelled.
    fn identity(&self, path: &Path) -> PathBuf {
        if let Some(known) = self.identities.borrow().get(path) {
            return known.clone();
        }
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.identities
            .borrow_mut()
            .insert(path.to_path_buf(), canonical.clone());
        canonical
    }

    fn stamp(&mut self, path: &Path) -> Option<SystemTime> {
        if let Some(time) = self.inputs.get(path) {
            return *time;
        }
        let time = modified(path);
        self.inputs.insert(path.to_path_buf(), time);
        time
    }

    fn load(
        &mut self,
        build: &Build,
        module: &Path,
        variant: &str,
    ) -> Result<Option<SystemTime>, Unavailable> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(Unavailable::Invalid);
        }
        if self.depth >= MAX_DEPTH {
            self.too_deep = true;
            return Err(Unavailable::Invalid);
        }
        self.depth += 1;
        let result = self.load_one(build, module, variant);
        self.depth -= 1;
        result
    }

    fn load_one(
        &mut self,
        build: &Build,
        module: &Path,
        variant: &str,
    ) -> Result<Option<SystemTime>, Unavailable> {
        // Aliases of one artifact (`a/../b`, symlinks) share a key.
        let key = self.identity(&build.xml);
        if let Some(time) = self.latest_inputs.get(&key) {
            return Ok(*time);
        }
        // Record the visit before loading dependencies in case reports refer to each other.
        self.latest_inputs.insert(key.clone(), None);
        let mut newest = None;
        let xml_time = self.stamp(&build.xml);
        // A report that appears later under another spelling of the variant changes this folder.
        if let Some(logs) = build.report.parent() {
            self.stamp(logs);
        }
        let report_time = self.stamp(&build.report);
        // The module's own sources are checked even when its outputs are missing: a parent that
        // merged an older version of them is stale.
        let src_dir = module.join("src");
        self.stamp(&src_dir);
        for set in fs::read_dir(src_dir).into_iter().flatten().flatten() {
            if source_set_matches(&set.file_name().to_string_lossy(), variant) {
                newest = newest.max(self.stamp(&set.path().join(NAME)));
            }
        }
        // The build script decides where the manifest comes from (`sourceSets`): it is watched,
        // and its content is compared with what an earlier load saw (below, once the age of
        // the merge is known). Scripts are not parsed.
        let mut scripts = Vec::new();
        for name in ["build.gradle", "build.gradle.kts"] {
            let script = module.join(name);
            let time = self.stamp(&script);
            if let Ok(text) = fs::read_to_string(&script) {
                scripts.push((script, time, content_hash(&text), configures_manifest(&text)));
            }
        }
        let (Some(xml_time), Some(report_time)) = (xml_time, report_time) else {
            self.missing_newest = self.missing_newest.max(newest);
            return Err(Unavailable::Missing);
        };
        let oldest = xml_time.min(report_time);
        let own = xml_time.max(report_time);
        for (script, time, hash, configures) in scripts {
            let newer = time.is_some_and(|t| t > oldest);
            match self.baseline.get(&script) {
                // Edited since a load that saw the build as it was: the merge is out of date.
                Some(old) if newer && *old != hash => newest = newest.max(time),
                // No load saw it before, and it may have moved the manifest (`srcFile`): the
                // merge cannot be trusted until a build is newer than it.
                None if newer && configures => newest = newest.max(time),
                _ => {
                    self.script_hashes.insert(script, hash);
                }
            }
        }
        self.artifacts.push(build.xml.clone());
        self.artifacts.push(build.report.clone());

        let text = fs::read_to_string(&build.report).map_err(|_| Unavailable::Missing)?;
        let mut report = parse_report(&text, module);
        if report.is_empty() {
            return Err(Unavailable::Invalid);
        }
        self.relocate_report(&mut report, module);
        for node in report.values() {
            for decision in node
                .element
                .iter()
                .chain(node.attributes.values().flatten())
            {
                // A REJECTED or IMPLIED record gives no link: it needs no report and says nothing
                // about freshness (the source-set checks above still apply).
                if decision.action == Action::Other {
                    continue;
                }
                if let Some((dependency, module, variant)) = Build::intermediate(&decision.path) {
                    // A dependency whose report is missing only loses its own links.
                    match self.load(&dependency, module, variant) {
                        Ok(time) => {
                            newest = newest.max(time);
                            newest = newest.max(self.rewritten(&dependency.xml, oldest));
                        }
                        Err(Unavailable::Stale) => {
                            self.partial = true;
                            return Err(Unavailable::Stale);
                        }
                        Err(_) => {
                            // Its links are gone and so is what it would have named as inputs.
                            self.partial = true;
                            newest = newest.max(self.missing_newest.take());
                        }
                    }
                } else {
                    let file = decision
                        .path
                        .to_str()
                        .and_then(|path| path.split_once("!/"))
                        .map_or(decision.path.as_ref(), |(archive, _)| Path::new(archive));
                    // Build leftovers and files of another checkout say nothing about freshness.
                    let tracked = !decision.outside && !self.build_output(&decision.path);
                    let stamp = if tracked { self.stamp(file) } else { None };
                    // An outside file only guards its own jump, not the whole view.
                    // A file newer than the report whose coordinates point into it was changed
                    // after they were written: its baseline is "none", so its jump stays off.
                    if decision.outside && decision.start.is_some() {
                        let time = modified(file).filter(|&t| t <= report_time);
                        self.outside_inputs.insert(file.to_path_buf(), time);
                    }
                    // Only a missing source of this project's own modules means the merge is stale.
                    if tracked
                        && stamp.is_none()
                        && decision.start.is_some()
                        && self.module_src(file)
                    {
                        self.partial = true;
                        return Err(Unavailable::Stale);
                    }
                    newest = newest.max(stamp);
                    let mut source = self.terminal_source(decision, module);
                    if source.kind != Kind::Generated {
                        source.position = Some((1, 1));
                        self.sources
                            .entry((source.kind, source.path.clone()))
                            .or_insert(source);
                    }
                }
            }
        }

        if newest.is_some_and(|time| time > oldest) {
            return Err(Unavailable::Stale);
        }
        let xml = fs::read_to_string(&build.xml).map_err(|_| Unavailable::Missing)?;
        self.outputs
            .insert(key.clone(), (own, content_hash(&xml) ^ content_hash(&text).rotate_left(1)));
        let spans = build_spans(&xml, &report, self, module)?;
        let longest_line = xml.lines().map(str::len).max().unwrap_or(0);
        let lines = std::iter::once(0)
            .chain(xml.match_indices('\n').map(|(index, _)| index + 1))
            .collect();
        let identity = self.identity(&build.xml);
        self.documents.insert(
            identity,
            Manifest {
                xml,
                spans,
                sources: Vec::new(),
                lines,
                longest_line,
            },
        );
        self.latest_inputs.insert(key, newest);
        Ok(newest)
    }

    /// When a dependency's outputs are newer than the parent's merge of them (`oldest`): their
    /// time, unless an earlier load saw the same content (the task ran again with the same
    /// inputs, so the parent's coordinates still hold). The content is recorded as the baseline
    /// while the parent's merge is the newer one.
    fn rewritten(&mut self, xml: &Path, oldest: SystemTime) -> Option<SystemTime> {
        let key = self.identity(xml);
        let &(own, hash) = self.outputs.get(&key)?;
        let same = self.baseline.get(&key) == Some(&hash);
        if own <= oldest || same {
            self.script_hashes.insert(key, hash);
            return None;
        }
        Some(own)
    }

    /// A file below a `build` folder that is not a merged manifest: AGP deletes these temp files.
    fn build_output(&self, path: &Path) -> bool {
        let relative = path.strip_prefix(&self.project.root).unwrap_or(path);
        Build::intermediate(path).is_none()
            && !gradle_cache(path)
            && !crate::libs::is_archive_path(path)
            && path.extension().is_none_or(|ext| ext != "aar")
            && relative.components().any(|c| c.as_os_str() == "build")
    }

    /// A file under `src` of one of the project's modules.
    fn module_src(&self, path: &Path) -> bool {
        self.project.module_of(path).is_some_and(|m| {
            path.strip_prefix(&m.dir)
                .is_ok_and(|rel| rel.starts_with("src"))
        })
    }

    /// Relocation rule (build caches restore reports written by another checkout):
    ///
    /// 1. The old checkout prefix is PROVEN only by a contributing record (not REJECTED or
    ///    IMPLIED) with no label that points at the report's OWN module manifest,
    ///    `<prefix>/<module>/src/<set>/AndroidManifest.xml`, in a module whose build script does
    ///    not move its manifest (`manifest.srcFile`). The most common such prefix wins.
    /// 2. A record is mapped into this checkout only if its path starts with that prefix AND
    ///    the mapped file is a local module's own default source manifest or merged-manifest
    ///    output (`<module>/src/<set>/AndroidManifest.xml`, `<module>/build/intermediates/...`).
    ///    A `[:module]` label must name that local module; a library label never maps.
    /// 3. Everything else stays where it is: an outside, read-only file.
    fn proven_prefix(&self, report: &Report, own: &Path) -> Option<String> {
        let root = &self.project.root;
        if self.custom_manifest(own) {
            return None;
        }
        let rel = own.strip_prefix(root).ok()?;
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for node in report.values() {
            for d in node
                .element
                .iter()
                .chain(node.attributes.values().flatten())
            {
                let foreign = d.path.is_absolute()
                    && !d.path.starts_with(root)
                    && !gradle_cache(&d.path)
                    && !crate::libs::is_archive_path(&d.path);
                if d.action == Action::Other || d.label.is_some() || !foreign {
                    continue;
                }
                let Some(text) = d.path.to_str() else {
                    continue;
                };
                let marker = Path::new("/").join(rel).join("src");
                let Some(marker) = marker.to_str() else {
                    continue;
                };
                // `<prefix><marker>/<set>/AndroidManifest.xml`
                let Some(at) = text.rfind(&format!("{marker}/")) else {
                    continue;
                };
                let tail = &text[at + marker.len() + 1..];
                if tail.split('/').count() == 2 && tail.ends_with("/AndroidManifest.xml") {
                    *counts.entry(text[..at].to_string()).or_default() += 1;
                }
            }
        }
        counts
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
            .map(|(prefix, _)| prefix)
    }

    /// Whether the module's source set cannot be proven to be the default: its script mentions
    /// source sets or a manifest setting in any spelling (`srcFile`, `manifest { }`, ...).
    fn custom_manifest(&self, dir: &Path) -> bool {
        ["build.gradle", "build.gradle.kts"]
            .iter()
            .any(|name| fs::read_to_string(dir.join(name)).is_ok_and(|t| configures_manifest(&t)))
    }

    fn relocation(
        &self,
        d: &Decision,
        own: &Path,
        prefix: &str,
        restored: bool,
    ) -> Option<PathBuf> {
        let root = &self.project.root;
        let path: &Path = &d.path;
        if !path.is_absolute()
            || path.starts_with(root)
            || gradle_cache(path)
            || crate::libs::is_archive_path(path)
            || path.extension().is_some_and(|ext| ext == "aar")
        {
            return None;
        }
        let module_dir = match d.label.as_deref() {
            Some(name) if name.starts_with(':') => self
                .project
                .modules
                .iter()
                .find(|m| m.name == name)?
                .dir
                .clone(),
            Some(_) => return None,
            None => own.to_path_buf(),
        };
        if self.custom_manifest(&module_dir) {
            return None;
        }
        let relative = path.to_str()?.strip_prefix(prefix)?.strip_prefix('/')?;
        let candidate = root.join(relative);
        let inside = candidate.strip_prefix(&module_dir).ok()?;
        let default_source = {
            let mut parts = inside.components();
            parts.next().is_some_and(|c| c.as_os_str() == "src")
                && parts.clone().count() == 2
                && candidate.file_name().is_some_and(|n| n == NAME)
        };
        let output = inside.starts_with("build") && Build::intermediate(&candidate).is_some();
        let root_module = module_dir == *root;
        // The root module's folders are `/src/` and `/build/` in any path: only a report restored
        // wholesale from another checkout, and a file that exists here, can use them.
        ((default_source || output) && (!root_module || (restored && candidate.exists())))
            .then_some(candidate)
    }

    fn relocate_report(&self, report: &mut Report, own: &Path) {
        let root = &self.project.root;
        // A report restored from another checkout has no record of this checkout's own sources.
        let restored = !report.values().any(|node| {
            node.element
                .iter()
                .chain(node.attributes.values().flatten())
                .any(|d| d.path.starts_with(root.join("src")))
        });
        let prefix = self.proven_prefix(report, own);
        for node in report.values_mut() {
            for d in node
                .element
                .iter_mut()
                .chain(node.attributes.values_mut().flatten())
            {
                let foreign = d.path.is_absolute()
                    && !d.path.starts_with(root)
                    && !gradle_cache(&d.path)
                    && !crate::libs::is_archive_path(&d.path)
                    && d.path.extension().is_none_or(|ext| ext != "aar");
                if !foreign {
                    continue;
                }
                match prefix
                    .as_deref()
                    .and_then(|p| self.relocation(d, own, p, restored))
                {
                    Some(mapped) => d.path = mapped.into(),
                    None => d.outside = true,
                }
            }
        }
    }

    fn terminal_source(&self, decision: &Decision, module: &Path) -> Source {
        let library = decision
            .label
            .as_ref()
            .filter(|name| !name.starts_with(':'))
            .cloned();
        let generated = self.build_output(&decision.path);
        let kind = if generated || decision.action == Action::Injected && decision.start.is_none() {
            Kind::Generated
        } else if library.is_some() || gradle_cache(&decision.path) {
            Kind::Library
        } else if let Some(project_module) = self.project.module_of(&decision.path) {
            if project_module.dir == self.owner {
                Kind::Own
            } else {
                Kind::Module
            }
        } else if decision.path.starts_with(module) || decision.label.is_some() {
            Kind::Module
        } else {
            Kind::Library
        };
        let path =
            if kind == Kind::Library && decision.path.extension().is_some_and(|ext| ext == "aar") {
                PathBuf::from(format!("{}!/{NAME}", decision.path.display())).into()
            } else {
                decision.path.clone()
            };
        Source {
            path,
            position: decision.start.filter(|_| !generated),
            kind,
            library,
            outside: decision.outside,
        }
    }

    /// The tag of the parent of the element that starts at `at` in `path`. `None` when the file
    /// is not readable XML or has no element there.
    fn parent_tag_at(&self, path: &Path, at: Position) -> Option<Arc<str>> {
        if let Some(known) = self.parent_tags.borrow().get(path) {
            return known.as_ref()?.get(&at).cloned();
        }
        let index = self.source_text(path).and_then(|text| {
            let doc = roxmltree::Document::parse(&text).ok()?;
            let mut map = HashMap::new();
            for node in doc.descendants().filter(roxmltree::Node::is_element) {
                if let Some(parent) = node.parent_element() {
                    let p = doc.text_pos_at(node.range().start);
                    map.insert((p.row, p.col), Arc::from(parent.tag_name().name()));
                }
            }
            Some(Arc::new(map))
        });
        let found = index.as_ref().and_then(|m| m.get(&at).cloned());
        self.parent_tags
            .borrow_mut()
            .insert(path.to_path_buf(), index);
        found
    }

    /// The source XML of a contributor, read once.
    fn source_text(&self, path: &Path) -> Option<Arc<str>> {
        if let Some(known) = self.source_texts.borrow().get(path) {
            return known.clone();
        }
        let text = fs::read_to_string(path).ok().map(Arc::from);
        self.source_texts
            .borrow_mut()
            .insert(path.to_path_buf(), text.clone());
        text
    }

    /// One merged element among several that share a single report record (two `<data>` in one
    /// filter): the same-tag sibling of the recorded source element that stands at the same
    /// index. `None` when the source cannot be read or has another number of such siblings.
    fn source_occurrence(&self, d: &Decision, index: usize, count: usize) -> Option<Occurrence> {
        let text = self.source_text(&d.path)?;
        let doc = roxmltree::Document::parse(&text).ok()?;
        let (line, col) = d.start?;
        let pos = |at: usize| {
            let p = doc.text_pos_at(at);
            (p.row, p.col)
        };
        let target = doc
            .descendants()
            .filter(roxmltree::Node::is_element)
            .find(|n| pos(n.range().start) == (line, col))?;
        let tag = target.tag_name().name();
        let siblings: Vec<_> = target
            .parent_element()?
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == tag)
            .collect();
        if siblings.len() != count {
            return None;
        }
        let sibling = siblings[index];
        let attrs = sibling
            .attributes()
            .map(|a| {
                let name = match a.namespace() {
                    Some(ANDROID) => format!("android:{}", a.name()),
                    Some(TOOLS) => format!("tools:{}", a.name()),
                    _ => a.name().to_string(),
                };
                (name, pos(a.range().start))
            })
            .collect();
        Some(Occurrence {
            start: pos(sibling.range().start),
            end: pos(sibling.range().end),
            attrs,
        })
    }

    /// The `index`-th of the `count` same-tag children (those `same` accepts) that the parent's
    /// own source element has. `None` unless the parent's source has exactly `count` of them: the
    /// report's record for a repeated key may belong to another parent, so a child is only
    /// trusted where it is found inside this parent.
    fn recover_child(
        &self,
        parent: &Decision,
        tag: &str,
        same: &dyn Fn(roxmltree::Node<'_, '_>) -> bool,
        index: usize,
        count: usize,
    ) -> Option<Occurrence> {
        let text = self.source_text(&parent.path)?;
        let doc = roxmltree::Document::parse(&text).ok()?;
        let (line, col) = parent.start?;
        let pos = |at: usize| {
            let p = doc.text_pos_at(at);
            (p.row, p.col)
        };
        let element = doc
            .descendants()
            .filter(roxmltree::Node::is_element)
            .find(|n| pos(n.range().start) == (line, col))?;
        let kids: Vec<_> = element
            .children()
            .filter(|n| {
                n.is_element() && n.tag_name().name() == tag && same(*n)
            })
            .collect();
        if kids.len() != count {
            return None;
        }
        let kid = kids.get(index)?;
        let attrs = kid
            .attributes()
            .map(|a| {
                let name = match a.namespace() {
                    Some(ANDROID) => format!("android:{}", a.name()),
                    Some(TOOLS) => format!("tools:{}", a.name()),
                    _ => a.name().to_string(),
                };
                (name, pos(a.range().start))
            })
            .collect();
        Some(Occurrence {
            start: pos(kid.range().start),
            end: pos(kid.range().end),
            attrs,
        })
    }

    fn origins(&self, records: &[&Decision], module: &Path) -> Arc<[Source]> {
        let mut sources = Vec::new();
        for record in records
            .iter()
            .filter(|record| record.action != Action::Other)
        {
            if let Some(doc) = self.documents.get(&self.identity(&record.path)) {
                let span = record.start.and_then(|(line, col)| {
                    let start = *doc.lines.get((line - 1) as usize)?;
                    doc.link_at(start + crate::lsp::offset(&doc.xml[start..], 0, col - 1))
                });
                if let Some(span) = span {
                    for source in span.sources.iter() {
                        if !sources.contains(source) {
                            sources.push(source.clone());
                        }
                    }
                }
            } else if Build::intermediate(&record.path).is_none() {
                let source = self.terminal_source(record, module);
                if !sources.contains(&source) {
                    sources.push(source);
                }
            }
        }
        sources.into()
    }
}

fn source_set_matches(set: &str, variant: &str) -> bool {
    set == "main"
        || variant
            .match_indices(|c: char| c.is_ascii_uppercase())
            .map(|(i, _)| i)
            .chain([variant.len()])
            .any(|end| {
                variant[..end].eq_ignore_ascii_case(set)
                    || variant[..end]
                        .get(end.saturating_sub(set.len())..)
                        .is_some_and(|tail| {
                            tail.eq_ignore_ascii_case(set)
                                && variant
                                    .as_bytes()
                                    .get(end - set.len())
                                    .is_some_and(u8::is_ascii_uppercase)
                        })
            })
}

pub fn gradle_cache(path: &Path) -> bool {
    path.ancestors().any(|p| {
        p.file_name().is_some_and(|name| name == "caches")
            && (p
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == ".gradle")
                || std::env::var_os("GRADLE_USER_HOME")
                    .is_some_and(|root| p.parent() == Some(Path::new(&root))))
    })
}

/// AGP's key of an `intent` or `intent-filter`: its children's identifying attributes, sorted.
fn filter_key(node: roxmltree::Node<'_, '_>) -> String {
    let mut parts = Vec::new();
    for child in node.children().filter(roxmltree::Node::is_element) {
        let tag = child.tag_name().name();
        let names: &[&str] = match tag {
            "action" | "category" => &["name"],
            "data" => &[
                "scheme",
                "host",
                "mimeType",
                "port",
                "path",
                "pathPattern",
                "pathPrefix",
            ],
            _ => &[],
        };
        parts.extend(names.iter().filter_map(|name| {
            child
                .attribute((ANDROID, *name))
                .map(|value| format!("{tag}:{name}:{value}"))
        }));
    }
    parts.sort_unstable();
    parts.join("+")
}

fn node_record<'a>(
    report: &'a Report,
    node: roxmltree::Node<'_, '_>,
    package: &str,
) -> Option<(&'a str, &'a NodeDecisions)> {
    let tag = node.tag_name().name();
    let android = |name| node.attribute((ANDROID, name));
    let key = match tag {
        "intent" | "intent-filter" => Some(filter_key(node)),
        "provider"
            if node
                .parent_element()
                .is_some_and(|n| n.has_tag_name("queries")) =>
        {
            android("authorities").map(str::to_owned)
        }
        "screen"
        | "sdk-library"
        | "uses-sdk-library"
        | "static-library"
        | "uses-static-library" => {
            let attributes: &[&str] = match tag {
                "screen" => &["screenSize", "screenDensity"],
                "sdk-library" => &["name", "versionMajor"],
                "uses-sdk-library" => &["name"],
                _ => &["name", "version"],
            };
            Some(
                attributes
                    .iter()
                    .copied()
                    .filter_map(android)
                    .collect::<Vec<_>>()
                    .join("+"),
            )
        }
        "attribution" => android("tag").map(str::to_owned),
        _ => android("name")
            .or_else(|| android("glEsVersion"))
            .or_else(|| android("accessDefaultComponents"))
            .map(str::to_owned),
    };
    // AGP appends `#<flag>` (`#!<flag>` when negated) to the key of a feature-flagged element
    // (manifest-merger 32.2.1 OrphanXmlElement.java:135-144, FeatureFlag.kt:33-45).
    let flag = node
        .attribute((ANDROID, "featureFlag"))
        .map_or_else(String::new, |flag| format!("#{flag}"));
    let get = |key: &str| {
        report
            .get_key_value(key)
            .map(|(key, node)| (key.as_str(), node))
    };
    if let Some(key) = key {
        if let Some(entry) = get(&format!("{tag}#{key}{flag}")) {
            return Some(entry);
        }
        if !package.is_empty() && (key.starts_with('.') || !key.contains('.')) {
            let key = key.trim_start_matches('.');
            if let Some(entry) = get(&format!("{tag}#{package}.{key}{flag}")) {
                return Some(entry);
            }
        }
    }
    get(&format!("{tag}{flag}"))
}

/// The records that belong under `parents`. When none lies inside a parent's range the records
/// are used as they are, unless `no_fallback`: a key that several parents share (two activities
/// with the same `meta-data`) is recorded once by AGP, so a record outside this parent's range
/// belongs to another one and must not be used.
fn scoped<'a>(
    records: &'a [Decision],
    parents: &[&Decision],
    no_fallback: bool,
) -> Vec<&'a Decision> {
    let within = |record: &Decision| parents.iter().any(|parent| parent.contains(record));
    if records.iter().any(within) {
        // Synthetic records have no range to match against.
        records
            .iter()
            .filter(|record| record.start.is_none() || within(record))
            .collect()
    } else if no_fallback {
        Vec::new()
    } else {
        records.iter().collect()
    }
}

fn build_spans(
    xml: &str,
    report: &Report,
    resolver: &Resolver<'_>,
    module: &Path,
) -> Result<Vec<Span>, Unavailable> {
    let doc = roxmltree::Document::parse(xml).map_err(|_| Unavailable::Invalid)?;
    let root = doc.root_element();
    if root.tag_name().name() != "manifest" {
        return Err(Unavailable::Invalid);
    }
    let package = root.attribute("package").unwrap_or_default();
    // For each element: the records its children are scoped by, and whether they are its own.
    // An element whose record could not be placed hands down its nearest placed ancestor's
    // records, so a child never falls back to a record of another parent.
    let mut records: HashMap<roxmltree::NodeId, (Vec<Decision>, bool)> = HashMap::new();
    let elements: Vec<_> = root
        .descendants()
        .filter(roxmltree::Node::is_element)
        .map(|node| (node, node_record(report, node, package)))
        .collect();
    // Report keys that elements under different parents share.
    let mut parents_of: HashMap<&str, std::collections::HashSet<Option<roxmltree::NodeId>>> =
        HashMap::new();
    for (node, record) in &elements {
        if let Some((key, _)) = record {
            parents_of
                .entry(key)
                .or_default()
                .insert(node.parent_element().map(|p| p.id()));
        }
    }
    let mut occurrences = HashMap::new();
    for (node, record) in &elements {
        if let Some((key, _)) = record {
            *occurrences
                .entry((node.parent_element(), *key))
                .or_insert(0) += 1;
        }
    }
    let mut seen = HashMap::new();
    let mut spans = Vec::new();
    for (node, record) in elements {
        let (key, decision) = record.map_or(("", None), |(key, decision)| (key, Some(decision)));
        let parent = node.parent_element();
        let (scope, parent_placed) = parent
            .and_then(|n| records.get(&n.id()))
            .cloned()
            .unwrap_or((Vec::new(), true));
        let parents: Vec<&Decision> = scope.iter().collect();
        let parents = parents.as_slice();
        // Intent-filter children repeat under many filters and share the filter's record, so
        // they keep the range-or-all rule; other shared keys (`meta-data`) need the evidence.
        let key_shared = parents_of.get(key).is_some_and(|set| set.len() > 1);
        let shared =
            key_shared && !matches!(node.tag_name().name(), "action" | "category" | "data");
        let mut origins = decision.map_or_else(Vec::new, |d| {
            scoped(
                &d.element,
                parents,
                !parent_placed || (shared && !parents.is_empty()),
            )
        });
        // A record for a key that elements under different parents share must come from an
        // element with this element's parent tag (a `meta-data` under `manifest` is not the
        // one under `application`).
        if key_shared {
            let want = node.parent_element().map(|p| p.tag_name().name());
            origins.retain(|d| {
                d.start
                    .and_then(|at| resolver.parent_tag_at(&d.path, at))
                    .is_none_or(|tag| Some(&*tag) == want)
            });
        }
        let occurrence = (parent, key);
        let mut remapped: Option<Decision> = None;
        let mut attr_positions: Option<HashMap<String, Position>> = None;
        let mut unlinked = false;
        // Deep-link filters (two activities may declare the same one) and their `action`,
        // `category` and `data` repeat under many parents but the report may record a key once.
        // A record that is not inside this parent's range is only evidence about another
        // parent: look for the child in this parent's own source (under an unplaced parent the
        // scope is an ancestor's, whose own children never have these tags: no link).
        let tag = node.tag_name().name();
        let count = occurrences.get(&occurrence).copied().unwrap_or(1);
        let fell_back = !parents.is_empty()
            && decision.is_some_and(|d| {
                !d.element.is_empty()
                    && !d
                        .element
                        .iter()
                        .any(|r| parents.iter().any(|p| p.contains(r)))
            });
        let mut recovered = false;
        if fell_back && matches!(tag, "action" | "category" | "data" | "intent-filter") {
            recovered = true;
            let at = if count > 1 {
                let index = seen.entry(occurrence).or_insert(0);
                *index += 1;
                *index - 1
            } else {
                0
            };
            let parent_record = parents
                .iter()
                .copied()
                .find(|p| p.start.is_some() && p.action != Action::Other);
            let name = node.attribute((ANDROID, "name"));
            // A filter is the one with the same key; a child the one with the same name.
            let filter = (tag == "intent-filter").then(|| filter_key(node));
            let same = |kid: roxmltree::Node<'_, '_>| match &filter {
                Some(key) => filter_key(kid) == *key,
                None => name.is_none_or(|v| kid.attribute((ANDROID, "name")) == Some(v)),
            };
            match parent_record.and_then(|p| {
                resolver
                    .recover_child(p, tag, &same, at, count)
                    .map(|o| (p, o))
            }) {
                Some((p, occ)) => {
                    remapped = Some(Decision {
                        start: Some(occ.start),
                        end: Some(occ.end),
                        ..p.clone()
                    });
                    attr_positions = Some(occ.attrs);
                }
                None => unlinked = true,
            }
        }
        if !recovered && occurrences.get(&occurrence).is_some_and(|&count| count > 1) {
            let added: Vec<_> = origins
                .iter()
                .copied()
                .filter(|d| d.action == Action::Added)
                .collect();
            let index = seen.entry(occurrence).or_insert(0);
            let at = *index;
            *index += 1;
            if added.len() == occurrences[&occurrence] {
                origins = vec![added[at]];
            } else {
                // One record covers several elements: find this one in the contributor's source.
                let contributing: Vec<_> = origins
                    .iter()
                    .copied()
                    .filter(|d| d.action != Action::Other && d.start.is_some())
                    .collect();
                if let [only] = contributing[..] {
                    match resolver.source_occurrence(only, at, occurrences[&occurrence]) {
                        Some(occ) => {
                            remapped = Some(Decision {
                                start: Some(occ.start),
                                end: Some(occ.end),
                                ..only.clone()
                            });
                            attr_positions = Some(occ.attrs);
                        }
                        None => unlinked = true,
                    }
                }
            }
        }
        // An element none of whose records could be placed has no link, nor have its attributes.
        if remapped.is_none() && origins.is_empty() && decision.is_some_and(|d| !d.element.is_empty())
        {
            unlinked = true;
        }
        let source = if unlinked {
            Arc::from([])
        } else if let Some(own) = &remapped {
            resolver.origins(&[own], module)
        } else {
            resolver.origins(&origins, module)
        };

        let range = node.range();
        let mut pos = range.start + 1;
        pos += xml[pos..]
            .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
            .ok_or(Unavailable::Invalid)?;
        spans.push(Span {
            range: range.start..pos,
            sources: source.clone(),
        });
        // roxmltree omits xmlns declarations from attributes. Scan the already-validated opening
        // tag to preserve exact byte ranges for both namespace declarations and ordinary attributes.
        loop {
            pos += xml[pos..].len() - xml[pos..].trim_start().len();
            if matches!(xml.as_bytes().get(pos), Some(b'/' | b'>')) {
                let end = pos + if xml.as_bytes()[pos] == b'/' { 2 } else { 1 };
                spans.push(Span {
                    range: pos..end,
                    sources: source.clone(),
                });
                if end < range.end
                    && let Some(close) = xml[..range.end].rfind('<')
                {
                    spans.push(Span {
                        range: close..range.end,
                        sources: source.clone(),
                    });
                }
                break;
            }
            let equals = pos + xml[pos..].find('=').ok_or(Unavailable::Invalid)?;
            let name = xml[pos..equals].trim_end();
            let value = xml[equals + 1..].trim_start();
            let quote = value.chars().next().ok_or(Unavailable::Invalid)?;
            let end =
                xml.len() - value.len() + value[1..].find(quote).ok_or(Unavailable::Invalid)? + 2;
            let canonical = name.split_once(':').and_then(|(prefix, local)| {
                match node.lookup_namespace_uri(Some(prefix)) {
                    Some(ANDROID) => Some(format!("android:{local}")),
                    Some(TOOLS) => Some(format!("tools:{local}")),
                    _ => None,
                }
            });
            let actions = decision.and_then(|d| {
                d.attributes
                    .get(name)
                    .or_else(|| d.attributes.get(canonical.as_deref()?))
            });
            let sources = if unlinked {
                Arc::from([])
            } else if let (Some(own), Some(positions)) = (&remapped, &attr_positions) {
                // The attribute records point at the first element: use this one's attribute.
                let moved: Vec<Decision> = actions
                    .into_iter()
                    .flatten()
                    .filter_map(|d| {
                        let at = canonical
                            .as_ref()
                            .and_then(|c| positions.get(c))
                            .or_else(|| positions.get(name))?;
                        // The position is in the element's own source file: so is the path.
                        Some(Decision {
                            start: Some(*at),
                            end: Some(*at),
                            path: own.path.clone(),
                            label: own.label.clone(),
                            outside: own.outside,
                            ..d.clone()
                        })
                    })
                    .collect();
                resolver.origins(&scoped(&moved, &[own], false), module)
            } else {
                actions.map_or_else(
                    || Arc::from([]),
                    |a| resolver.origins(&scoped(a, &origins, shared), module),
                )
            };
            spans.push(Span {
                range: pos..end,
                sources,
            });
            pos = end;
        }
        let own = if unlinked {
            scope
        } else if let Some(own) = remapped {
            vec![own]
        } else {
            origins.into_iter().cloned().collect()
        };
        records.insert(node.id(), (own, !unlinked));
    }
    spans.sort_unstable_by_key(|span| span.range.start);
    Ok(spans)
}

#[cfg(test)]
#[path = "manifest_tests.rs"]
pub(crate) mod tests;
