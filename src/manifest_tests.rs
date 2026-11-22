use super::*;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/merged manifest"
);

pub(crate) struct Fixture(pub PathBuf);

impl Fixture {
    pub(crate) fn new(name: &str) -> Self {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("droid lite manifest {name} {}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let fixture = Self(root);
        for path in [
            "settings.gradle",
            "build.gradle",
            "app/build.gradle",
            "feature/build.gradle",
            "nosrc/build.gradle",
            "app/src/main/AndroidManifest.xml",
            "app/src/release/AndroidManifest.xml",
            "feature/src/main/AndroidManifest.xml",
        ] {
            fixture.write(
                fixture.0.join(path),
                &fs::read_to_string(Path::new(FIXTURE).join(path)).unwrap(),
            );
        }
        fixture.write(
            fixture
                .0
                .join(".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml"),
            include_str!("../tests/fixtures/merged manifest/aar/AndroidManifest.xml"),
        );
        for (module, variant) in [
            ("app", "debug"),
            ("app", "release"),
            ("feature", "debug"),
            ("feature", "release"),
            ("nosrc", "debug"),
        ] {
            let inputs = Path::new(FIXTURE).join(format!("outputs/{module}/{variant}"));
            let output = Build::new(&fixture.0.join(module), variant);
            // Libraries write process<Variant>Manifest, apps process<Variant>MainManifest.
            let xml = if module == "app" {
                output.xml.clone()
            } else {
                output.library_xml_candidates()[0].clone()
            };
            fixture.write(xml, &fs::read_to_string(inputs.join("merged.xml")).unwrap());
            let report = fs::read_to_string(inputs.join("report.txt"))
                .unwrap()
                .replace(
                    "@FIXTURE@/aar",
                    "@FIXTURE@/.gradle/caches/transforms/fixture/transformed/library",
                )
                .replace("@FIXTURE@", fixture.0.to_str().unwrap());
            fixture.write(output.report, &report);
        }
        fixture
    }

    pub(crate) fn make_large(&self) {
        use std::fmt::Write as _;
        let module = self.0.join("app");
        let source = module.join("src/main/AndroidManifest.xml");
        let build = Build::new(&module, "debug");
        let mut xml = format!("<manifest xmlns:android=\"{ANDROID}\">\n");
        let mut report = format!(
            "-- Merging decision tree log ---\nmanifest\nADDED from {}:1:1\n",
            source.display()
        );
        for i in 0..1398 {
            writeln!(
                xml,
                "    <uses-permission android:name=\"example.permission.{i}\" />"
            )
            .unwrap();
            writeln!(report, "uses-permission#example.permission.{i}\nADDED from {}:{}:5\n\tandroid:name\n\t\tADDED from {}:{}:22", source.display(), i + 2, source.display(), i + 2).unwrap();
        }
        xml.push_str("</manifest>\n");
        fs::write(&source, &xml).unwrap();
        fs::write(&build.xml, &xml).unwrap();
        fs::write(&build.report, report).unwrap();
    }

    /// Rewrites a module's report after the build, so it is newer than every source.
    pub(crate) fn edit_report(&self, module: &str, variant: &str, edit: impl FnOnce(String) -> String) {
        let build = Build::new(&self.0.join(module), variant);
        let text = edit(fs::read_to_string(&build.report).unwrap());
        fs::write(&build.report, text).unwrap();
        // The merged XML must stay at least as new as the sources the test adds.
        let xml = [build.xml.clone()]
            .into_iter()
            .chain(build.library_xml_candidates())
            .find(|xml| xml.exists())
            .unwrap();
        fs::File::options()
            .write(true)
            .open(xml)
            .unwrap()
            .set_modified(SystemTime::now())
            .unwrap();
    }

    fn write(&self, path: PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn load(&self, variant: &str) -> Snapshot {
        Snapshot::load(&Project::open(&self.0), &self.0.join("app"), variant)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn contributors<'a>(doc: &'a Manifest, token: &str) -> &'a [Source] {
    let start = doc
        .xml
        .find(token)
        .unwrap_or_else(|| panic!("Missing {token}"));
    &doc.link_at(start).unwrap().sources
}

#[test]
fn merger_report_traces_shared_nodes_attributes_and_tools_decisions() {
    let fixture = Fixture::new("shared");
    let doc = fixture.load("debug").result.unwrap();
    let application = contributors(&doc, "<activity");
    assert_eq!(application.len(), 2);
    assert_eq!(application[0].kind, Kind::Own);
    assert_eq!(application[1].kind, Kind::Module);
    assert!(
        application[1]
            .path
            .ends_with("feature/src/main/AndroidManifest.xml")
    );
    let feature_attr = &contributors(&doc, "android:enabled")[0];
    assert_eq!(feature_attr.position, Some((3, 42)));
    assert!(
        feature_attr
            .path
            .ends_with("feature/src/main/AndroidManifest.xml")
    );
    assert_eq!(contributors(&doc, "android:label").len(), 1);
    assert_eq!(
        contributors(&doc, "android:label")[0].position,
        Some((3, 18))
    );
    assert!(!doc.xml.contains("allowBackup"));
    assert!(!doc.xml.contains("Removed"));
    assert!(!doc.xml.contains("tools:"));
    let injected = &contributors(&doc, "android:minSdkVersion")[0];
    assert_eq!(injected.kind, Kind::Generated);
    assert_eq!(injected.position, None);
    let library = &contributors(&doc, "<receiver")[0];
    assert_eq!(library.kind, Kind::Library);
    assert_eq!(library.position, Some((3, 9)));
    assert!(
        library
            .path
            .ends_with("transformed/library/AndroidManifest.xml")
    );
    assert!(
        library
            .path
            .to_string_lossy()
            .contains("droid lite manifest")
    );
}

#[test]
fn missing_and_stale_reports_require_a_build_and_variants_are_independent() {
    let fixture = Fixture::new("freshness");
    let debug = Build::new(&fixture.0.join("app"), "debug");
    assert!(
        !fixture
            .load("debug")
            .result
            .unwrap()
            .xml
            .contains("INTERNET")
    );
    assert!(
        fixture
            .load("release")
            .result
            .unwrap()
            .xml
            .contains("INTERNET")
    );

    let original = fs::read_to_string(&debug.report).unwrap();
    fs::remove_file(&debug.report).unwrap();
    assert_eq!(
        fixture.load("debug").result.err(),
        Some(Unavailable::Missing)
    );
    fs::write(&debug.report, original).unwrap();
    let release = Build::new(&fixture.0.join("app"), "release");
    let source = fixture.0.join("app/src/release/AndroidManifest.xml");
    let mtime = fs::metadata(source).unwrap().modified().unwrap();
    fs::File::options()
        .write(true)
        .open(&release.report)
        .unwrap()
        .set_modified(mtime - std::time::Duration::from_secs(1))
        .unwrap();
    assert_eq!(
        fixture.load("release").result.err(),
        Some(Unavailable::Stale)
    );
    assert!(fixture.load("debug").result.is_ok());

    let feature = Build::new(&fixture.0.join("feature"), "debug");
    let project = Project::open(&fixture.0);
    let library = feature.library_xml_candidates();
    let fallback = library[1].clone();
    fs::rename(&library[0], &fallback).unwrap();
    let feature_module = fixture.0.join("feature");
    assert!(
        Snapshot::load(&project, &feature_module, "debug")
            .result
            .is_ok()
    );
    fs::rename(fallback, &library[0]).unwrap();
    fs::remove_file(feature.report).unwrap();
    assert_eq!(
        fixture.load("debug").result.err(),
        Some(Unavailable::Missing)
    );
}

#[test]
fn loads_a_1400_line_merged_manifest_quickly() {
    let fixture = Fixture::new("perf");
    fixture.make_large();
    let module = fixture.0.join("app");
    let project = Project::open(&fixture.0);
    let start = std::time::Instant::now();
    let doc = Snapshot::load(&project, &module, "debug").result.unwrap();
    let elapsed = start.elapsed();
    eprintln!("1,400-line manifest loaded in {elapsed:?}");
    assert_eq!(doc.xml.lines().count(), 1400);
    assert!(
        doc.link_at(doc.xml.rfind("example.permission.").unwrap())
            .is_some()
    );
    // Generous on purpose: a loaded CI machine must not fail this. The time is logged above.
    assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");
}

#[test]
fn an_aar_location_opens_the_manifest_entry() {
    use std::io::Write as _;
    let fixture = Fixture::new("archive");
    let archive = fixture.0.join(".gradle/caches/library with space.aar");
    let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
    zip.start_file(NAME, zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(include_bytes!(
        "../tests/fixtures/merged manifest/aar/AndroidManifest.xml"
    ))
    .unwrap();
    zip.finish().unwrap();

    let build = Build::new(&fixture.0.join("app"), "debug");
    let report = fs::read_to_string(&build.report).unwrap().replace(
        &fixture
            .0
            .join(".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml")
            .display()
            .to_string(),
        &archive.display().to_string(),
    );
    fs::write(build.report, report).unwrap();
    fs::File::options()
        .write(true)
        .open(build.xml)
        .unwrap()
        .set_modified(SystemTime::now())
        .unwrap();
    let doc = fixture.load("debug").result.unwrap();
    let source = &contributors(&doc, "<receiver")[0];
    assert_eq!(source.kind, Kind::Library);
    assert_eq!(source.position, Some((3, 9)));
    assert!(crate::libs::is_archive_path(&source.path));
    assert!(
        crate::libs::read_entry(&source.path)
            .unwrap()
            .contains(".LibraryReceiver")
    );
}

fn only<'a>(doc: &'a Manifest, token: &str) -> &'a Source {
    let sources = contributors(doc, token);
    assert_eq!(sources.len(), 1, "{sources:?}");
    &sources[0]
}

#[test]
fn a_deleted_build_temp_manifest_is_generated_and_never_stale() {
    let fixture = Fixture::new("nosrc");
    let temp = fixture.0.join(
        "nosrc/build/intermediates/tmp/ProcessLibraryManifest/debug/tempAndroidManifest123.xml",
    );
    assert!(!temp.exists());
    assert!(!fixture.0.join("nosrc/src").exists());
    let doc = fixture
        .load("debug")
        .result
        .expect("a missing AGP temp file must not make the whole view stale");
    let token = "<uses-permission android:name=\"example.permission.NOSRC";
    let source = only(&doc, token);
    assert_eq!(source.kind, Kind::Generated);
    assert_eq!(source.position, None);
    // The rest of the view still links to real sources.
    assert_eq!(contributors(&doc, "<activity")[0].kind, Kind::Own);
    // No temp file is listed as a source either.
    assert!(doc.sources.iter().all(|s| !s.path.starts_with(fixture.0.join("nosrc"))));
}

#[test]
fn a_build_folder_path_that_is_not_a_merged_manifest_is_generated() {
    let fixture = Fixture::new("packaged");
    let packaged = fixture
        .0
        .join("feature/build/intermediates/packaged_manifests/debug/AndroidManifest.xml");
    let src = fixture.0.join("feature/src/main/AndroidManifest.xml");
    fixture.edit_report("feature", "debug", |text| {
        text.replace(
            &format!("{}:3:9-67", src.display()),
            &format!("{}:3:9-67", packaged.display()),
        )
    });
    fs::create_dir_all(packaged.parent().unwrap()).unwrap();
    fs::write(&packaged, "<manifest/>").unwrap();
    let doc = fixture.load("debug").result.unwrap();
    let sources = contributors(&doc, "<activity");
    assert_eq!(sources.last().unwrap().kind, Kind::Generated);
    assert_eq!(sources.last().unwrap().position, None);
}

#[test]
fn a_source_from_another_checkout_is_remapped_by_its_module_suffix() {
    let fixture = Fixture::new("foreign");
    let src = fixture.0.join("feature/src/main/AndroidManifest.xml");
    let foreign = "/Users/someone/OtherCheckout-wt-1/feature/src/main/AndroidManifest.xml";
    fixture.edit_report("feature", "debug", |text| {
        text.replace(&src.display().to_string(), foreign)
    });
    let doc = fixture.load("debug").result.unwrap();
    let source = &contributors(&doc, "<activity")[1];
    assert_eq!(source.path.as_ref(), src);
    assert_eq!(source.kind, Kind::Module);
    assert!(!source.outside);
    // Staleness follows the remapped file in this project.
    let report = Build::new(&fixture.0.join("feature"), "debug").report;
    let before = fs::metadata(&report).unwrap().modified().unwrap();
    fs::File::options()
        .write(true)
        .open(&src)
        .unwrap()
        .set_modified(before + std::time::Duration::from_secs(5))
        .unwrap();
    assert_eq!(fixture.load("debug").result.err(), Some(Unavailable::Stale));
}

#[test]
fn a_source_with_no_counterpart_here_is_outside_and_never_stale() {
    let fixture = Fixture::new("outside");
    let src = fixture.0.join("feature/src/main/AndroidManifest.xml");
    let foreign = "/Users/someone/OtherCheckout/zzz/src/main/AndroidManifest.xml";
    fixture.edit_report("feature", "debug", |text| {
        text.replace(&src.display().to_string(), foreign)
    });
    let doc = fixture.load("debug").result.unwrap();
    let source = &contributors(&doc, "<activity")[1];
    assert_eq!(source.path.to_str(), Some(foreign));
    assert!(source.outside);
    assert!(source.position.is_some());
}

#[test]
fn a_missing_gradle_cache_library_keeps_its_link_and_the_view_loads() {
    let fixture = Fixture::new("nolibrary");
    fs::remove_dir_all(fixture.0.join(".gradle/caches/transforms/fixture/transformed/library"))
        .unwrap();
    let doc = fixture
        .load("debug")
        .result
        .expect("a deleted cache folder must not stale the view");
    let source = &contributors(&doc, "<receiver")[0];
    assert_eq!(source.kind, Kind::Library);
    assert_eq!(source.position, Some((3, 9)));
    assert!(!source.path.exists());
}

#[test]
fn a_missing_module_source_is_still_stale() {
    let fixture = Fixture::new("gone");
    fs::remove_file(fixture.0.join("feature/src/main/AndroidManifest.xml")).unwrap();
    assert_eq!(fixture.load("debug").result.err(), Some(Unavailable::Stale));
}

#[test]
fn an_attribution_is_matched_by_its_tag() {
    let fixture = Fixture::new("attribution");
    let doc = fixture.load("debug").result.unwrap();
    let source = only(&doc, "<attribution");
    assert_eq!(source.kind, Kind::Own);
    assert_eq!(source.position, Some((8, 5)));
    assert_eq!(only(&doc, "android:tag").position, Some((8, 18)));
}

#[test]
fn manifest_sources_skip_rejected_and_implied_decisions() {
    let fixture = Fixture::new("rejected");
    let rejected = fixture.0.join("rejected/src/main/AndroidManifest.xml");
    fs::create_dir_all(rejected.parent().unwrap()).unwrap();
    fs::write(&rejected, "<manifest/>").unwrap();
    fixture.edit_report("app", "debug", |text| {
        text.replace(
            "uses-permission#android.permission.WRITE_EXTERNAL_STORAGE\nIMPLIED from ",
            &format!(
                "uses-permission#android.permission.WRITE_EXTERNAL_STORAGE\nREJECTED from [:rejected] {}:1:1\nIMPLIED from ",
                rejected.display()
            ),
        )
    });
    let doc = fixture.load("debug").result.unwrap();
    assert!(doc.sources.iter().any(|s| s.kind == Kind::Own));
    assert!(
        doc.sources.iter().all(|s| !s.path.starts_with(fixture.0.join("rejected"))),
        "{:?}",
        doc.sources
    );
    // IMPLIED points at the app's own manifest, which is still listed through its real decisions.
}

#[test]
fn crlf_merged_xml_keeps_no_carriage_return_in_a_row() {
    let fixture = Fixture::new("crlf");
    let build = Build::new(&fixture.0.join("app"), "debug");
    let xml = fs::read_to_string(&build.xml).unwrap().replace('\n', "\r\n");
    fs::write(&build.xml, xml).unwrap();
    let doc = fixture.load("debug").result.unwrap();
    for row in 0..doc.line_count() {
        let range = doc.line_range(row);
        assert!(!doc.xml[range].ends_with('\r'), "row {row}");
    }
    assert!(doc.xml.contains("\r\n"));
}

/// One-off measurement on a real AGP build. Run with
/// `REAL_APP_ROOT=<project> cargo test real_app -- --ignored --nocapture`.
#[test]
#[ignore]
fn real_app_loads_and_reports_its_time() {
    let Some(root) = std::env::var_os("REAL_APP_ROOT").map(PathBuf::from) else {
        return;
    };
    let project = Project::open(&root);
    let start = std::time::Instant::now();
    let snapshot = Snapshot::load(&project, &root.join("app"), "debug");
    let elapsed = start.elapsed();
    let check = std::time::Instant::now();
    let changed = snapshot.changed();
    eprintln!(
        "real app: load {elapsed:?}, changed() {:?} (changed={changed}), inputs {}",
        check.elapsed(),
        snapshot.inputs.len()
    );
    match &snapshot.result {
        Ok(doc) => eprintln!(
            "ok: {} lines, {} spans, {} sources",
            doc.line_count(),
            doc.spans.len(),
            doc.sources.len()
        ),
        Err(reason) => eprintln!("unavailable: {reason:?}"),
    }
}
